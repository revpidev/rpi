//! HTTP headers that MCP 2026-07-28 mirrors from the request body:
//! `Mcp-Method`, `Mcp-Name`, and `Mcp-Param-*` for tool arguments a tool's
//! input schema marks with `x-mcp-header` (port of
//! `packages/mcp/src/protocol/http-headers.ts` @ 23b38e60, v1.10.0).

use std::collections::{HashMap, HashSet};

use base64::Engine;
use serde_json::{Map, Value};

/// One tool argument mirrored into a header: the `properties` path to it and
/// the header name part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolHeaderBinding {
    pub path: Vec<String>,
    pub header: String,
}

/// A tool's header bindings, or why its `x-mcp-header` annotations are
/// invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolHeaderBindings {
    Valid(Vec<ToolHeaderBinding>),
    Invalid(String),
}

const HEADER_ANNOTATION: &str = "x-mcp-header";
const MAX_SCHEMA_DEPTH: usize = 64;
const DATA_KEYWORDS: [&str; 4] = ["const", "default", "enum", "examples"];
const PRIMITIVE_TYPES: [&str; 3] = ["string", "integer", "boolean"];

fn looks_like_base64_sentinel(value: &str) -> bool {
    value.starts_with("=?base64?") && value.ends_with("?=") && value.len() >= "=?base64??=".len()
}

/// A header value for `value`: as is when it is plain ASCII without leading
/// or trailing whitespace, otherwise Base64 of its UTF-8 in the
/// `=?base64?…?=` form. Values that look like that form are encoded too, so
/// they are not mistaken for it.
pub fn encode_header_value(value: &str) -> String {
    let plain = value == value.trim()
        && !looks_like_base64_sentinel(value)
        && value
            .chars()
            .all(|character| ('\u{20}'..='\u{7e}').contains(&character));
    if plain {
        return value.to_owned();
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(value.as_bytes());
    format!("=?base64?{encoded}?=")
}

/// `Mcp-Method`, and `Mcp-Name` for the methods that name a tool, prompt, or
/// resource.
pub fn standard_request_headers(method: &str, params: &Value) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("Mcp-Method".to_owned(), method.to_owned());
    let name = match method {
        "resources/read" => params.get("uri").and_then(Value::as_str),
        "tools/call" | "prompts/get" => params.get("name").and_then(Value::as_str),
        _ => None,
    }
    .filter(|name| !name.is_empty());
    if let Some(name) = name {
        headers.insert("Mcp-Name".to_owned(), encode_header_value(name));
    }
    headers
}

/// The arguments a tool mirrors into headers (wire input). Annotations are
/// valid only on `string`, `integer`, and `boolean` properties reached from
/// the schema root through `properties` alone, with non-empty token names
/// that are unique ignoring case. Clients on HTTP exclude tools with an
/// invalid annotation.
pub fn tool_header_bindings(input_schema: &Value) -> ToolHeaderBindings {
    let mut bindings: Vec<ToolHeaderBinding> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut problem: Option<String> = None;
    let Some(root) = input_schema.as_object() else {
        return ToolHeaderBindings::Valid(bindings);
    };

    fn visit(
        schema: &Value,
        path: Option<&[String]>,
        depth: usize,
        bindings: &mut Vec<ToolHeaderBinding>,
        seen: &mut HashSet<String>,
        problem: &mut Option<String>,
    ) {
        if problem.is_some() || depth > MAX_SCHEMA_DEPTH {
            return;
        }
        if let Some(items) = schema.as_array() {
            for item in items {
                visit(item, None, depth + 1, bindings, seen, problem);
            }
            return;
        }
        let Some(object) = schema.as_object() else {
            return;
        };
        if object.contains_key(HEADER_ANNOTATION) {
            let Some(path) = path else {
                *problem = Some(format!("{HEADER_ANNOTATION} outside of nested properties"));
                return;
            };
            match read_annotation(object, seen) {
                Ok(header) => {
                    seen.insert(header.to_ascii_lowercase());
                    bindings.push(ToolHeaderBinding {
                        path: path.to_vec(),
                        header,
                    });
                }
                Err(reason) => {
                    *problem = Some(reason);
                    return;
                }
            }
        }
        for (key, value) in object {
            if key == "properties"
                && let Some(path) = path
                && let Some(properties) = value.as_object()
            {
                for (name, property) in properties {
                    let mut next = path.to_vec();
                    next.push(name.clone());
                    visit(property, Some(&next), depth + 1, bindings, seen, problem);
                }
            } else if key != HEADER_ANNOTATION && !DATA_KEYWORDS.contains(&key.as_str()) {
                visit(value, None, depth + 1, bindings, seen, problem);
            }
        }
    }

    if let Some(properties) = root.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            let path = vec![name.clone()];
            visit(
                property,
                Some(&path),
                1,
                &mut bindings,
                &mut seen,
                &mut problem,
            );
        }
    }
    for (key, value) in root {
        if key == HEADER_ANNOTATION {
            if problem.is_none() {
                problem = Some(format!("{HEADER_ANNOTATION} on the schema root"));
            }
        } else if key != "properties" && !DATA_KEYWORDS.contains(&key.as_str()) {
            visit(value, None, 1, &mut bindings, &mut seen, &mut problem);
        }
    }
    match problem {
        Some(reason) => ToolHeaderBindings::Invalid(reason),
        None => ToolHeaderBindings::Valid(bindings),
    }
}

fn read_annotation(schema: &Map<String, Value>, seen: &HashSet<String>) -> Result<String, String> {
    let invalid = |reason: String| format!("{HEADER_ANNOTATION} {reason}");
    let Some(header) = schema.get(HEADER_ANNOTATION).and_then(Value::as_str) else {
        return Err(invalid("must be a non-empty string".to_owned()));
    };
    if header.is_empty() {
        return Err(invalid("must be a non-empty string".to_owned()));
    }
    if !is_header_token(header) {
        return Err(invalid(format!("\"{header}\" is not a valid header name")));
    }
    if seen.contains(&header.to_ascii_lowercase()) {
        return Err(invalid(format!("\"{header}\" is not unique")));
    }
    let types: Vec<Option<&str>> = match schema.get("type") {
        Some(Value::Array(types)) => types
            .iter()
            .filter(|value| value.as_str() != Some("null"))
            .map(Value::as_str)
            .collect(),
        Some(Value::String(kind)) => vec![Some(kind.as_str())],
        _ => vec![None],
    };
    let valid_type =
        types.len() == 1 && types[0].is_some_and(|kind| PRIMITIVE_TYPES.contains(&kind));
    if !valid_type {
        return Err(invalid(format!(
            "\"{header}\" must be on a string, integer, or boolean property"
        )));
    }
    Ok(header.to_owned())
}

fn is_header_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// `Mcp-Param-*` headers for a tool call. Arguments that are absent, null, or
/// not primitive get no header.
pub fn tool_param_headers(
    bindings: &[ToolHeaderBinding],
    args: Option<&Value>,
) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    for binding in bindings {
        let mut value = args;
        for key in &binding.path {
            value = value.and_then(|value| value.get(key));
        }
        if let Some(encoded) = value.and_then(param_header_value) {
            headers.insert(format!("Mcp-Param-{}", binding.header), encoded);
        }
    }
    headers
}

fn param_header_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(encode_header_value(text)),
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Some(integer.to_string())
            } else if let Some(integer) = number.as_u64() {
                Some(integer.to_string())
            } else {
                let float = number.as_f64()?;
                (float.is_finite() && float.fract() == 0.0).then(|| {
                    if float >= i64::MIN as f64 && float <= i64::MAX as f64 {
                        (float as i64).to_string()
                    } else {
                        float.to_string()
                    }
                })
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn encodes_header_values_like_the_spec_examples() {
        for (value, encoded) in [
            ("us-west1", "us-west1"),
            ("us west 1", "us west 1"),
            ("", ""),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("\tindented", "=?base64?CWluZGVudGVk?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
        ] {
            assert_eq!(encode_header_value(value), encoded, "{value:?}");
        }
    }

    #[test]
    fn standard_headers_name_method_and_entity() {
        assert_eq!(
            standard_request_headers("tools/list", &json!({})),
            HashMap::from([("Mcp-Method".to_owned(), "tools/list".to_owned())])
        );
        assert_eq!(
            standard_request_headers("tools/call", &json!({"name": "my-tool"})).get("Mcp-Name"),
            Some(&"my-tool".to_owned())
        );
        assert_eq!(
            standard_request_headers("prompts/get", &json!({"name": "greet"})).get("Mcp-Name"),
            Some(&"greet".to_owned())
        );
        assert_eq!(
            standard_request_headers("resources/read", &json!({"uri": "file:///a%20b.txt"}))
                .get("Mcp-Name"),
            Some(&"file:///a%20b.txt".to_owned())
        );
        assert_eq!(
            standard_request_headers("tools/call", &json!({"name": "café"})).get("Mcp-Name"),
            Some(&"=?base64?Y2Fmw6k=?=".to_owned())
        );
    }

    #[test]
    fn collects_annotations_through_properties_only() {
        let bindings = tool_header_bindings(&json!({
            "type": "object",
            "properties": {
                "region": {"type": "string", "x-mcp-header": "Region"},
                "options": {
                    "type": "object",
                    "properties": {"verbose": {"type": ["boolean", "null"], "x-mcp-header": "Verbose"}}
                },
                "count": {"type": "integer", "x-mcp-header": "Count"},
                "query": {"type": "string"}
            }
        }));
        assert_eq!(
            bindings,
            ToolHeaderBindings::Valid(vec![
                ToolHeaderBinding {
                    path: vec!["region".to_owned()],
                    header: "Region".to_owned()
                },
                ToolHeaderBinding {
                    path: vec!["options".to_owned(), "verbose".to_owned()],
                    header: "Verbose".to_owned()
                },
                ToolHeaderBinding {
                    path: vec!["count".to_owned()],
                    header: "Count".to_owned()
                },
            ])
        );
        assert_eq!(
            tool_header_bindings(&json!({
                "type": "object",
                "properties": {"config": {"type": "object", "default": {"x-mcp-header": "nope"}}}
            })),
            ToolHeaderBindings::Valid(Vec::new())
        );
    }

    #[test]
    fn rejects_invalid_annotations() {
        let invalid_cases = [
            json!({"value": {"type": "string", "x-mcp-header": ""}}),
            json!({"data": {"type": "object", "x-mcp-header": "Data"}}),
            json!({"items": {"type": "array", "items": {"type": "string"}, "x-mcp-header": "Items"}}),
            json!({"nil": {"type": "null", "x-mcp-header": "Nil"}}),
            json!({"ratio": {"type": "number", "x-mcp-header": "Ratio"}}),
            json!({"value": {"x-mcp-header": "Value"}}),
            json!({
                "field1": {"type": "string", "x-mcp-header": "Region"},
                "field2": {"type": "string", "x-mcp-header": "Region"}
            }),
            json!({
                "field1": {"type": "string", "x-mcp-header": "MyField"},
                "field2": {"type": "string", "x-mcp-header": "myfield"}
            }),
            json!({"value": {"type": "string", "x-mcp-header": "My Region"}}),
            json!({"value": {"type": "string", "x-mcp-header": "Region:Primary"}}),
            json!({"value": {"type": "string", "x-mcp-header": "Région"}}),
            json!({"value": {"type": "string", "x-mcp-header": "Region\t1"}}),
            json!({"list": {"type": "array", "items": {"type": "string", "x-mcp-header": "Item"}}}),
            json!({"value": {"anyOf": [{"type": "string", "x-mcp-header": "Value"}]}}),
        ];
        for properties in invalid_cases {
            let schema = json!({"type": "object", "properties": properties});
            assert!(
                matches!(
                    tool_header_bindings(&schema),
                    ToolHeaderBindings::Invalid(_)
                ),
                "{schema}"
            );
        }
        assert!(matches!(
            tool_header_bindings(&json!({
                "type": "object",
                "$defs": {"id": {"type": "string", "x-mcp-header": "Id"}}
            })),
            ToolHeaderBindings::Invalid(_)
        ));
        assert!(matches!(
            tool_header_bindings(&json!({"type": "object", "x-mcp-header": "Root"})),
            ToolHeaderBindings::Invalid(_)
        ));
    }

    #[test]
    fn mirrors_primitive_arguments_into_param_headers() {
        let bindings = vec![
            ToolHeaderBinding {
                path: vec!["region".to_owned()],
                header: "Region".to_owned(),
            },
            ToolHeaderBinding {
                path: vec!["priority".to_owned()],
                header: "Priority".to_owned(),
            },
            ToolHeaderBinding {
                path: vec!["verbose".to_owned()],
                header: "Verbose".to_owned(),
            },
            ToolHeaderBinding {
                path: vec!["options".to_owned(), "mode".to_owned()],
                header: "Mode".to_owned(),
            },
        ];
        let args = json!({
            "region": " us-west1",
            "priority": 42,
            "verbose": false,
            "options": {"mode": "fast"}
        });
        assert_eq!(
            tool_param_headers(&bindings, Some(&args)),
            HashMap::from([
                (
                    "Mcp-Param-Region".to_owned(),
                    "=?base64?IHVzLXdlc3Qx?=".to_owned()
                ),
                ("Mcp-Param-Priority".to_owned(), "42".to_owned()),
                ("Mcp-Param-Verbose".to_owned(), "false".to_owned()),
                ("Mcp-Param-Mode".to_owned(), "fast".to_owned()),
            ])
        );
        let omitted = json!({"region": null, "priority": 1.5, "options": "flat"});
        assert!(tool_param_headers(&bindings, Some(&omitted)).is_empty());
        assert!(tool_param_headers(&bindings, None).is_empty());
    }
}
