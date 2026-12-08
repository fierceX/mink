use crate::model::{SpanKind, SpanStatus, TraceGraph, TraceSpan};
use crate::schema::{
    MINK_BILLING_TURN_ID, MINK_DEPTH, MINK_ROOT_SESSION_ID, MINK_SESSION_ID, MINK_SPAN_KIND,
    MINK_TIMING_SOURCE, SERVICE_NAME,
};
use anyhow::Result;
use serde_json::{Value, json};

/// Serialize a [`TraceGraph`] to an OpenTelemetry OTLP/JSON
/// `ExportTraceServiceRequest` value following OTel GenAI semantic conventions.
pub fn to_otlp_value(graph: &TraceGraph) -> Result<Value> {
    let otlp_spans: Vec<Value> = graph
        .spans
        .iter()
        .map(|span| span_to_otlp(&graph.trace_id, span))
        .collect();

    Ok(json!({
        "resourceSpans": [
            {
                "resource": {
                    "attributes": [
                        kv_string(SERVICE_NAME, "mink"),
                        kv_string(MINK_ROOT_SESSION_ID, &graph.root_session_id),
                    ]
                },
                "scopeSpans": [
                    {
                        "scope": {
                            "name": "mink-trace",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "spans": otlp_spans,
                    }
                ]
            }
        ]
    }))
}

/// Serialize a [`TraceGraph`] to an OpenTelemetry OTLP/JSON string.
pub fn to_otlp_json(graph: &TraceGraph) -> Result<String> {
    Ok(serde_json::to_string_pretty(&to_otlp_value(graph)?)?)
}

fn span_to_otlp(trace_id: &str, span: &TraceSpan) -> Value {
    let start_ns = (u128::from(span.start_ms) * 1_000_000).to_string();
    let end_ns = (u128::from(span.end_ms.max(span.start_ms)) * 1_000_000).to_string();

    // OTel SpanKind: 1 = INTERNAL, 3 = CLIENT (outbound LLM API call)
    let otlp_kind = match span.kind {
        SpanKind::LlmRequest => 3,
        _ => 1,
    };

    let mut attrs = Vec::new();
    attrs.push(kv_string(MINK_SPAN_KIND, span.kind.as_str()));
    attrs.push(kv_string(MINK_SESSION_ID, &span.session_id));
    if let Some(btid) = &span.billing_turn_id {
        attrs.push(kv_string(MINK_BILLING_TURN_ID, btid));
    }
    attrs.push(kv_string(MINK_TIMING_SOURCE, span.timing_source.as_str()));
    attrs.push(kv_int(MINK_DEPTH, i64::from(span.depth)));

    for (key, value) in &span.attributes {
        if key == MINK_SESSION_ID {
            continue;
        }
        if let Some(attr) = value_to_otlp_attr(key, value) {
            attrs.push(attr);
        }
    }

    let status = match span.status {
        SpanStatus::Ok => json!({ "code": 1 }),
        SpanStatus::Error => json!({ "code": 2, "message": "error" }),
        SpanStatus::Cancelled => json!({ "code": 2, "message": "cancelled" }),
    };

    let mut obj = serde_json::Map::new();
    obj.insert("traceId".into(), Value::String(trace_id.to_string()));
    obj.insert("spanId".into(), Value::String(span.span_id.clone()));
    if let Some(parent) = &span.parent_span_id {
        obj.insert("parentSpanId".into(), Value::String(parent.clone()));
    }
    obj.insert("name".into(), Value::String(span.name.clone()));
    obj.insert("kind".into(), Value::from(otlp_kind));
    obj.insert("startTimeUnixNano".into(), Value::String(start_ns));
    obj.insert("endTimeUnixNano".into(), Value::String(end_ns));
    obj.insert("attributes".into(), Value::Array(attrs));
    obj.insert("status".into(), status);
    Value::Object(obj)
}

fn kv_string(key: &str, value: &str) -> Value {
    json!({
        "key": key,
        "value": { "stringValue": value }
    })
}

fn kv_int(key: &str, value: i64) -> Value {
    json!({
        "key": key,
        "value": { "intValue": value.to_string() }
    })
}

fn otlp_u64_value(value: u64) -> Value {
    if i64::try_from(value).is_ok() {
        json!({ "intValue": value.to_string() })
    } else {
        json!({ "stringValue": value.to_string() })
    }
}

fn value_to_otlp_attr(key: &str, value: &Value) -> Option<Value> {
    let otlp_val = match value {
        Value::Null => return None,
        Value::Bool(b) => json!({ "boolValue": b }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                json!({ "intValue": i.to_string() })
            } else if let Some(u) = n.as_u64() {
                otlp_u64_value(u)
            } else {
                let f = n.as_f64()?;
                json!({ "doubleValue": f })
            }
        }
        Value::String(s) => json!({ "stringValue": s }),
        Value::Array(arr) => {
            let values: Vec<Value> = arr
                .iter()
                .filter_map(|item| match item {
                    Value::String(s) => Some(json!({ "stringValue": s })),
                    Value::Bool(b) => Some(json!({ "boolValue": b })),
                    Value::Number(n) => n
                        .as_i64()
                        .map(|i| json!({ "intValue": i.to_string() }))
                        .or_else(|| n.as_u64().map(otlp_u64_value))
                        .or_else(|| n.as_f64().map(|f| json!({ "doubleValue": f }))),
                    _ => None,
                })
                .collect();
            json!({ "arrayValue": { "values": values } })
        }
        Value::Object(_) => json!({ "stringValue": value.to_string() }),
    };
    Some(json!({ "key": key, "value": otlp_val }))
}
