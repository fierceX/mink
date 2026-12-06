use serde_json::{Map, Value};

#[derive(Debug, Clone)]
pub struct NormalizedSchema {
    pub schema: Value,
    /// True when the original MCP schema explicitly permitted open top-level
    /// keys (`additionalProperties: true` or a sub-schema).
    pub relaxed_open_properties: bool,
}

/// Normalize an MCP tool `inputSchema` so it satisfies `mink-core`'s
/// `validate_custom_tools` invariants:
/// - top-level `"type": "object"`
/// - top-level `"additionalProperties": false`
pub fn normalize_input_schema(raw: &Value) -> NormalizedSchema {
    let mut obj = match raw.as_object() {
        Some(map) => map.clone(),
        None => Map::new(),
    };

    let has_open_additional = match obj.get("additionalProperties") {
        Some(Value::Bool(false)) | None => false,
        Some(_) => true,
    };
    let has_composite_or_pattern = obj.contains_key("oneOf")
        || obj.contains_key("anyOf")
        || obj.contains_key("allOf")
        || obj.contains_key("patternProperties");
    let relaxed_open_properties = has_open_additional || has_composite_or_pattern;

    obj.insert("type".to_string(), Value::String("object".to_string()));
    if !obj.contains_key("properties") || !obj["properties"].is_object() {
        obj.insert("properties".to_string(), Value::Object(Map::new()));
    }
    obj.insert("additionalProperties".to_string(), Value::Bool(false));

    NormalizedSchema {
        schema: Value::Object(obj),
        relaxed_open_properties,
    }
}
