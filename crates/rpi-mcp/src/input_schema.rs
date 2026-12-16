use serde_json::{Map, Value};

pub fn normalize_mcp_input_schema(schema: &Map<String, Value>) -> Map<String, Value> {
    let mut normalized = schema.clone();
    normalized
        .entry("type")
        .or_insert_with(|| Value::String("object".to_owned()));
    normalized
        .entry("properties")
        .or_insert_with(|| Value::Object(Map::new()));
    normalized
}

/// Property names every provider accepts: Anthropic rejects a whole request
/// with a tool schema that has another (`input-schema.ts:16`).
fn valid_property_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

/// `isMcpInputSchemaDeclarable` (input-schema.ts:22): whether every property
/// name in the input schema, at any depth, is one LLM tool APIs accept. A
/// tool with another name (`$vectorSearch`, `StartTime<`) cannot be declared
/// to the model, only called by programs such as code mode scripts.
pub fn is_mcp_input_schema_declarable(schema: &Value) -> bool {
    // The server's schema is wire input of any JSON shape.
    match schema {
        Value::Array(items) => items.iter().all(is_mcp_input_schema_declarable),
        Value::Object(object) => object.iter().all(|(key, value)| {
            if key == "properties"
                && let Some(properties) = value.as_object()
            {
                return properties.iter().all(|(name, property)| {
                    valid_property_name(name) && is_mcp_input_schema_declarable(property)
                });
            }
            matches!(key.as_str(), "const" | "enum" | "default" | "examples")
                || is_mcp_input_schema_declarable(value)
        }),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn defaults_only_missing_object_fields() {
        let normalized = normalize_mcp_input_schema(&Map::new());
        assert_eq!(normalized["type"], "object");
        assert_eq!(normalized["properties"], serde_json::json!({}));
        let custom = normalize_mcp_input_schema(&Map::from_iter([
            ("type".to_owned(), Value::String("string".to_owned())),
            ("properties".to_owned(), Value::Null),
        ]));
        assert_eq!(custom["type"], "string");
        assert_eq!(custom["properties"], Value::Null);
    }

    #[test]
    fn accepts_provider_safe_property_names_at_any_depth() {
        assert!(is_mcp_input_schema_declarable(&json!({
            "type": "object",
            "properties": {"a.b-c_1": {"type": "string"}}
        })));
        // Names in data (enum values, defaults) are not property names.
        assert!(is_mcp_input_schema_declarable(&json!({
            "properties": {"op": {"enum": ["$gt"], "default": {"$gt": 1}}}
        })));
    }

    #[test]
    fn rejects_provider_rejected_property_names() {
        assert!(!is_mcp_input_schema_declarable(&json!({
            "properties": {"$vectorSearch": {}}
        })));
        assert!(!is_mcp_input_schema_declarable(&json!({
            "properties": {"filter": {"properties": {"StartTime<": {}}}}
        })));
        assert!(!is_mcp_input_schema_declarable(&json!({
            "properties": {},
            "$defs": {"x": {"properties": {"a b": {}}}}
        })));
        assert!(!is_mcp_input_schema_declarable(&json!({
            "properties": {"x".repeat(65): {}}
        })));
    }
}
