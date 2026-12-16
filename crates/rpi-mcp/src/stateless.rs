//! Wire rules of the stateless MCP revision (2026-07-28): request metadata,
//! result types, and the `server/discover` result (port of
//! `packages/mcp/src/protocol/stateless.ts` @ 23b38e60, v1.10.0).

use serde_json::{Map, Value, json};

use crate::protocol::{McpError, is_object};
use crate::types::{
    Implementation, LoggingLevel, STATELESS_PROTOCOL_VERSION, ServerCapabilities,
    SubscriptionFilter,
};

/// Error code of a request whose `Mcp-*` headers do not match its body
/// (MCP 2026-07-28).
pub const HEADER_MISMATCH_ERROR_CODE: i64 = -32020;

/// Error codes MCP 2026-07-28 reserves: header mismatch, missing required
/// client capability, and unsupported protocol version. Only servers of that
/// revision send them.
pub const STATELESS_ERROR_CODES: [i64; 3] = [HEADER_MISMATCH_ERROR_CODE, -32021, -32022];

/// What every stateless request declares about the client in its `_meta`.
#[derive(Debug, Clone, PartialEq)]
pub struct StatelessRequestMeta {
    pub protocol_version: String,
    pub client_info: Value,
    pub client_capabilities: Value,
    pub log_level: Option<LoggingLevel>,
}

/// `params` with the stateless request metadata added to its `_meta`,
/// keeping the `_meta` keys it has.
pub fn with_stateless_meta(params: Option<&Value>, meta: &StatelessRequestMeta) -> Value {
    let mut result = match params {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    let mut request_meta = match result.get("_meta") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    request_meta.insert(
        "io.modelcontextprotocol/protocolVersion".to_owned(),
        Value::String(meta.protocol_version.clone()),
    );
    request_meta.insert(
        "io.modelcontextprotocol/clientInfo".to_owned(),
        meta.client_info.clone(),
    );
    request_meta.insert(
        "io.modelcontextprotocol/clientCapabilities".to_owned(),
        meta.client_capabilities.clone(),
    );
    if let Some(log_level) = meta.log_level {
        request_meta.insert(
            "io.modelcontextprotocol/logLevel".to_owned(),
            Value::String(log_level.as_str().to_owned()),
        );
    }
    result.insert("_meta".to_owned(), Value::Object(request_meta));
    Value::Object(result)
}

/// A result of a stateless request, by `resultType`.
#[derive(Debug, Clone, PartialEq)]
pub enum StatelessResult {
    Complete(Value),
    InputRequired {
        input_requests: Map<String, Value>,
        request_state: Option<String>,
    },
    /// A result type an MCP extension defines (`upload_required`, say); the
    /// whole result, unchecked.
    Extension {
        result_type: String,
        result: Value,
    },
}

/// `readStatelessResult` (stateless.ts:57): read the `resultType` of a
/// stateless result (wire input).
pub fn read_stateless_result(method: &str, value: &Value) -> Result<StatelessResult, McpError> {
    let Some(object) = value.as_object() else {
        return Err(invalid(format!("Invalid MCP {method} result")));
    };
    let result_type = object.get("resultType");
    match result_type {
        None => return Ok(StatelessResult::Complete(value.clone())),
        Some(Value::String(kind)) if kind == "complete" => {
            return Ok(StatelessResult::Complete(value.clone()));
        }
        Some(Value::String(kind)) => {
            if kind != "input_required" {
                return Ok(StatelessResult::Extension {
                    result_type: kind.clone(),
                    result: value.clone(),
                });
            }
        }
        Some(other) => {
            return Err(invalid(format!(
                "Unsupported MCP {method} result type: {}",
                js_string(other)
            )));
        }
    }
    let input_requests = object.get("inputRequests");
    if let Some(requests) = input_requests
        && !is_input_requests(requests)
    {
        return Err(invalid(format!(
            "Invalid input requests in MCP {method} result"
        )));
    }
    let request_state = match object.get("requestState") {
        None => None,
        Some(Value::String(state)) => Some(state.clone()),
        Some(_) => {
            return Err(invalid(format!(
                "Invalid request state in MCP {method} result"
            )));
        }
    };
    if input_requests.is_none() && request_state.is_none() {
        return Err(invalid(format!(
            "MCP {method} result requires input but names neither input requests nor request state"
        )));
    }
    Ok(StatelessResult::InputRequired {
        input_requests: input_requests
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        request_state,
    })
}

fn is_input_requests(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.values().all(|request| {
        is_object(request)
            && request.get("method").is_some_and(Value::is_string)
            && request
                .get("params")
                .is_none_or(|params| params.is_null() || is_object(params))
    })
}

/// `DiscoverResult` (types.ts:67): the answer to `server/discover`.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoverResult {
    pub supported_versions: Vec<String>,
    pub capabilities: ServerCapabilities,
    pub instructions: Option<String>,
    pub meta: Option<Value>,
}

/// `validateDiscoverResult` (stateless.ts:81): validate a `server/discover`
/// result (wire input), with the server's name and version from its `_meta`.
pub fn validate_discover_result(
    value: &Value,
) -> Result<(DiscoverResult, Option<Implementation>), McpError> {
    let Some(object) = value.as_object() else {
        return Err(invalid("Invalid MCP server/discover result"));
    };
    let supported_versions = object
        .get("supportedVersions")
        .and_then(Value::as_array)
        .filter(|versions| versions.iter().all(Value::is_string));
    let capabilities = object
        .get("capabilities")
        .filter(|capabilities| is_object(capabilities));
    let instructions = match object.get("instructions") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(invalid("Invalid MCP server/discover result")),
    };
    let (Some(supported_versions), Some(capabilities)) = (supported_versions, capabilities) else {
        return Err(invalid("Invalid MCP server/discover result"));
    };
    let capabilities: ServerCapabilities = serde_json::from_value(capabilities.clone())
        .map_err(|_| invalid("Invalid MCP server/discover result"))?;
    let meta = object
        .get("_meta")
        .cloned()
        .filter(|value| !value.is_null());
    let result = DiscoverResult {
        supported_versions: supported_versions
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        capabilities,
        instructions,
        meta: meta.clone(),
    };
    // Servers SHOULD name themselves, but need not.
    let info = meta
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("io.modelcontextprotocol/serverInfo"))
        .and_then(Value::as_object);
    let Some(info) = info else {
        return Ok((result, None));
    };
    let (Some(name), Some(version)) = (
        info.get("name").and_then(Value::as_str),
        info.get("version").and_then(Value::as_str),
    ) else {
        return Ok((result, None));
    };
    let server_info = Implementation {
        name: name.to_owned(),
        version: version.to_owned(),
        title: info.get("title").and_then(Value::as_str).map(str::to_owned),
    };
    Ok((result, Some(server_info)))
}

/// `subscriptionIdOf` (stateless.ts:100): the subscription a notification
/// belongs to (`_meta`), by the id of its `subscriptions/listen` request.
pub fn subscription_id_of(params: &Value) -> Option<&Value> {
    params
        .as_object()
        .and_then(|params| params.get("_meta"))
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("io.modelcontextprotocol/subscriptionId"))
}

/// `readSubscriptionFilter` (stateless.ts:110): the notification types a
/// `notifications/subscriptions/acknowledged` agrees to (wire input).
pub fn read_subscription_filter(params: &Value) -> SubscriptionFilter {
    let Some(value) = params
        .as_object()
        .and_then(|params| params.get("notifications"))
        .and_then(Value::as_object)
    else {
        return SubscriptionFilter::default();
    };
    let flag = |key: &str| value.get(key).and_then(Value::as_bool);
    let resource_subscriptions = value
        .get("resourceSubscriptions")
        .and_then(Value::as_array)
        .filter(|uris| uris.iter().all(Value::is_string))
        .map(|uris| {
            uris.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    SubscriptionFilter {
        tools_list_changed: flag("toolsListChanged"),
        prompts_list_changed: flag("promptsListChanged"),
        resources_list_changed: flag("resourcesListChanged"),
        resource_subscriptions,
    }
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Null => "null".to_owned(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn invalid(message: impl Into<String>) -> McpError {
    McpError::Invalid(message.into())
}

/// Convenience: the stateless request metadata with the client's version.
pub fn request_meta(
    client_info: Implementation,
    client_capabilities: Value,
    log_level: Option<LoggingLevel>,
) -> StatelessRequestMeta {
    StatelessRequestMeta {
        protocol_version: STATELESS_PROTOCOL_VERSION.to_owned(),
        client_info: json!(client_info),
        client_capabilities,
        log_level,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_stateless_meta_keeps_existing_meta() {
        let meta = StatelessRequestMeta {
            protocol_version: STATELESS_PROTOCOL_VERSION.to_owned(),
            client_info: json!({"name": "c", "version": "1"}),
            client_capabilities: json!({"roots": {}}),
            log_level: Some(LoggingLevel::Info),
        };
        let params = json!({"name": "tool", "_meta": {"progressToken": 3}});
        let result = with_stateless_meta(Some(&params), &meta);
        assert_eq!(result["name"], "tool");
        assert_eq!(result["_meta"]["progressToken"], 3);
        assert_eq!(
            result["_meta"]["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
        assert_eq!(result["_meta"]["io.modelcontextprotocol/logLevel"], "info");
        let none = with_stateless_meta(None, &meta);
        assert!(none.as_object().is_some_and(|map| map.len() == 1));
    }

    #[test]
    fn reads_stateless_result_variants() {
        assert_eq!(
            read_stateless_result("tools/list", &json!({"tools": []})).unwrap(),
            StatelessResult::Complete(json!({"tools": []}))
        );
        assert!(matches!(
            read_stateless_result(
                "tools/call",
                &json!({"resultType": "input_required", "inputRequests": {"r": {"method": "roots/list"}}, "requestState": "s"})
            )
            .unwrap(),
            StatelessResult::InputRequired { request_state: Some(_), .. }
        ));
        assert!(matches!(
            read_stateless_result("tools/call", &json!({"resultType": "upload_required"})).unwrap(),
            StatelessResult::Extension { .. }
        ));
        assert!(
            read_stateless_result("tools/list", &json!({"resultType": 1}))
                .unwrap_err()
                .to_string()
                .contains("Unsupported MCP tools/list result type: 1")
        );
        assert!(
            read_stateless_result("tools/list", &json!({"resultType": "input_required"}))
                .unwrap_err()
                .to_string()
                .contains("names neither input requests nor request state")
        );
        assert!(
            read_stateless_result(
                "tools/list",
                &json!({"resultType": "input_required", "inputRequests": {"r": {"params": {}}}})
            )
            .unwrap_err()
            .to_string()
            .contains("Invalid input requests")
        );
    }

    #[test]
    fn validates_discover_result_and_server_info() {
        let (result, info) = validate_discover_result(&json!({
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {}, "extensions": {"files": {}}},
            "instructions": "hi",
            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "s", "version": "3", "title": "S"}}
        }))
        .unwrap();
        assert_eq!(result.supported_versions, ["2026-07-28"]);
        assert!(result.capabilities.extensions.is_some());
        assert_eq!(info.unwrap().name, "s");
        assert!(
            validate_discover_result(&json!({"supportedVersions": [1], "capabilities": {}}))
                .is_err()
        );
        assert!(
            validate_discover_result(
                &json!({"supportedVersions": [], "capabilities": {}, "instructions": null})
            )
            .is_err()
        );
    }

    #[test]
    fn reads_subscription_filter_and_id() {
        let params = json!({
            "notifications": {"toolsListChanged": true, "bogus": 1, "resourceSubscriptions": ["file:///a"]},
            "_meta": {"io.modelcontextprotocol/subscriptionId": 7}
        });
        assert_eq!(subscription_id_of(&params), Some(&json!(7)));
        let filter = read_subscription_filter(&params);
        assert_eq!(filter.tools_list_changed, Some(true));
        assert_eq!(filter.prompts_list_changed, None);
        assert_eq!(
            filter.resource_subscriptions,
            Some(vec!["file:///a".to_owned()])
        );
    }
}
