//! `tool_search`: BM25 tool discovery over the tools that are not declared to
//! the model (`codemode`/`deferred` exposure). Port of
//! `packages/coding-agent/src/extensions/tool-search/tool.ts` @ Pi v1.10.0
//! (23b38e60).
//!
//! The ranker is the shared `rpi_codemode::discovery::search_catalog`, the
//! same one behind `searchTools()` and `api()` in codemode scripts.

use std::collections::HashSet;
use std::sync::Arc;

use rpi_codemode::discovery::{DiscoveryCatalog, DiscoveryTool, search_catalog};
use rpi_ext_host::api::ExtensionApi;
use rpi_ext_host::loader::InlineExtension;
use rpi_ext_host::types::{ToolDefinition, ToolExposure, ToolNamespace};
use serde_json::{Value, json};

pub const TOOL_SEARCH_TOOL_NAME: &str = "tool_search";
pub const DEFAULT_TOOL_SEARCH_LIMIT: usize = 8;

/// `toolSearchSchema` (tool.ts:20-25 at Pi v1.10.0).
pub fn tool_search_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": { "type": "string", "description": "Search query for deferred tools." },
            "limit": { "type": "number", "description": format!("Maximum number of tools to return. Defaults to {DEFAULT_TOOL_SEARCH_LIMIT}.") },
        },
        "required": ["query"],
        "additionalProperties": false,
    })
}

/// `TOOL_SEARCH_DESCRIPTION` (tool.ts:90 at Pi v1.10.0).
pub const TOOL_SEARCH_DESCRIPTION: &str = "# Tool discovery\n\nSearches over deferred tool metadata with BM25 and exposes matching tools for the next model call.\n\nSome of the tools, such as tools of MCP servers, may not have been provided to you upfront, and you should use this tool (`tool_search`) to search for the required tools. For MCP tool discovery, always use `tool_search`.";

/// `isSearchable` (tool.ts:48-50 at Pi v1.10.0).
fn is_searchable(exposure: ToolExposure) -> bool {
    matches!(exposure, ToolExposure::Codemode | ToolExposure::Deferred)
}

struct SearchableTool {
    name: String,
    description: String,
    parameters: Value,
    exposure: ToolExposure,
    namespace: Option<ToolNamespace>,
}

fn parse_searchable_tools(api: &ExtensionApi) -> Vec<SearchableTool> {
    api.get_all_tools()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|tool| {
            let object = tool.as_object()?;
            let name = object.get("name")?.as_str()?.to_owned();
            let description = object
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let parameters = object.get("parameters").cloned().unwrap_or(Value::Null);
            let exposure = object
                .get("exposure")
                .and_then(|value| serde_json::from_value::<ToolExposure>(value.clone()).ok())
                .unwrap_or_default();
            let namespace = object
                .get("namespace")
                .filter(|value| !value.is_null())
                .and_then(|value| serde_json::from_value::<ToolNamespace>(value.clone()).ok());
            Some(SearchableTool {
                name,
                description,
                parameters,
                exposure,
                namespace,
            })
        })
        .collect()
}

/// Rank the searchable tools that are not active yet and activate the
/// matches, so the next model call declares them (`searchAndLoad`,
/// tool.ts:56-84 at Pi v1.10.0). A tool whose parameter names providers
/// reject (an MCP tool moved off `direct`) would fail every request, so it is
/// filtered out.
pub fn search_and_load(api: &ExtensionApi, query: &str, limit: usize) -> Vec<(String, String)> {
    let active = api.get_active_tools().unwrap_or_default();
    let active_set: HashSet<&str> = active.iter().map(String::as_str).collect();
    let candidates: Vec<SearchableTool> = parse_searchable_tools(api)
        .into_iter()
        .filter(|tool| {
            is_searchable(tool.exposure)
                && !active_set.contains(tool.name.as_str())
                && rpi_mcp::is_mcp_input_schema_declarable(&tool.parameters)
        })
        .collect();
    let catalog = DiscoveryCatalog {
        tools: candidates
            .iter()
            .map(|tool| DiscoveryTool {
                name: tool.name.clone(),
                description: Some(tool.description.clone()),
                input_schema: Some(tool.parameters.clone()),
                output_schema: None,
                namespace: tool
                    .namespace
                    .as_ref()
                    .map(|namespace| namespace.name.clone()),
            })
            .collect(),
        namespaces: candidates
            .iter()
            .filter_map(|tool| tool.namespace.as_ref())
            .map(|namespace| {
                crate::extensions::codemode::description::discovery_namespace(namespace, false)
            })
            .collect(),
    };
    let matches: Vec<String> = search_catalog(&catalog, query, limit, None)
        .into_iter()
        .map(|tool| tool.name.clone())
        .collect();
    if !matches.is_empty() {
        let mut names: Vec<String> = active.clone();
        names.extend(matches.iter().cloned());
        let _ = api.set_active_tools(names);
    }
    matches
        .into_iter()
        .map(|name| {
            let description = candidates
                .iter()
                .find(|tool| tool.name == name)
                .map(|tool| tool.description.clone())
                .unwrap_or_default();
            (name, description)
        })
        .collect()
}

/// `createToolSearchToolDefinition` (tool.ts:92-118 at Pi v1.10.0).
pub fn create_tool_search_tool_definition(api: ExtensionApi) -> ToolDefinition {
    ToolDefinition {
        name: TOOL_SEARCH_TOOL_NAME.to_owned(),
        label: TOOL_SEARCH_TOOL_NAME.to_owned(),
        description: TOOL_SEARCH_DESCRIPTION.to_owned(),
        prompt_snippet: Some(
            "Search for tools that are not loaded yet and load the matches".to_owned(),
        ),
        prompt_guidelines: None,
        parameters: tool_search_schema(),
        constrained_sampling: None,
        output_schema: None,
        // Searching is not something scripts need; it changes what the model
        // sees (tool.ts:105 at Pi v1.10.0).
        exposure: ToolExposure::ModelOnly,
        namespace: None,
        annotations: None,
        default_active: Some(false),
        prepare_loadout: None,
        reaches_tools: Some(crate::core::extensions::reaches_all_tools()),
        render_shell: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(move |request, _ctx| {
            let api = api.clone();
            Box::pin(async move {
                let params = request.params;
                let query = params
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                if query.is_empty() {
                    return Err("query must not be empty".to_owned());
                }
                let limit = match params.get("limit") {
                    None | Some(Value::Null) => DEFAULT_TOOL_SEARCH_LIMIT,
                    Some(value) => {
                        let Some(number) = value.as_f64() else {
                            return Err("limit must be a positive integer".to_owned());
                        };
                        if number.fract() != 0.0 || number <= 0.0 {
                            return Err("limit must be a positive integer".to_owned());
                        }
                        number as usize
                    }
                };
                let tools = search_and_load(&api, &query, limit);
                let text = if tools.is_empty() {
                    "No matching tools found.".to_owned()
                } else {
                    let listing: Vec<String> = tools
                        .iter()
                        .map(|(name, description)| {
                            let first_line = description.trim().lines().next().unwrap_or("");
                            format!("- {name}: {first_line}")
                        })
                        .collect();
                    format!(
                        "Loaded {} tool{}. They are available from your next call:\n{}",
                        tools.len(),
                        if tools.len() == 1 { "" } else { "s" },
                        listing.join("\n")
                    )
                };
                Ok(rpi_agent::types::AgentToolResult {
                    content: vec![rpi_ai::types::ToolResultContent::Text(
                        rpi_ai::types::TextContent {
                            text,
                            text_signature: None,
                        },
                    )],
                    details: json!({ "loaded": tools.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>() }),
                    ..Default::default()
                })
            })
        }),
        render_call: None,
        render_result: None,
    }
}

/// The built-in hidden `tool_search` extension.
pub fn inline_extension() -> InlineExtension {
    InlineExtension::Named {
        name: "tool-search".to_owned(),
        hidden: true,
        // `extensions/index.ts:12`: replaceable builtin.
        replaceable: true,
        builtin: true,
        factory: Arc::new(|api| {
            Box::pin(async move {
                api.register_tool(create_tool_search_tool_definition(api.clone()))
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        }),
    }
}
