//! MCP tool adaptation (port of
//! `packages/coding-agent/src/extensions/mcp/tools.ts` @ fb0fe823,
//! v1.7.0; first ported @ b4afdddf, v1.5.2).
//!
//! Results map onto the model-facing content (text and images). Text over
//! 20 KB keeps its start and end with the middle cut out, and the full text
//! is saved to a mode-0600 temp file. Codemode scripts receive the whole
//! `CallToolResult` without `_meta`, never truncated. MCP errors
//! (`isError`) are error results for the model but still resolve for
//! scripts.

use std::sync::Arc;

use rpi_agent::types::AgentToolResult;
use rpi_ai::types::{ImageContent, TextContent, ToolResultContent};
use rpi_ext_host::types::{
    ComponentTree, ToolAnnotations, ToolDefinition, ToolExecuteRequest, ToolExposure,
    ToolNamespace, ToolRenderContext, ToolRenderResultOptions, ToolRenderers,
};
use rpi_mcp::content::{LlmContent, block_to_llm_content};
use rpi_mcp::protocol::McpError;
use rpi_mcp::types::{CallToolResult, ProgressNotification, Tool as McpTool};
use serde_json::{Map, Value, json};

use super::config::McpExposure;

/// `MCP_OUTPUT_MAX_BYTES` (tools.ts:46).
pub const MCP_OUTPUT_MAX_BYTES: usize = rpi_mcp::MCP_OUTPUT_MAX_BYTES;
/// `OUTPUT_PREVIEW_LINES` (tools.ts:51).
const OUTPUT_PREVIEW_LINES: usize = 5;
/// Tool that reads the resources named by resource links (tools.ts:53).
pub const READ_MCP_RESOURCE_TOOL: &str = "read_mcp_resource";

/// `McpToolDetails` (tools.ts:61).
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolDetails {
    pub server: String,
    pub tool: String,
    /// Temp file with the full text output, when the text was truncated.
    pub full_output_path: Option<String>,
}

impl McpToolDetails {
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("server".to_owned(), Value::String(self.server.clone()));
        map.insert("tool".to_owned(), Value::String(self.tool.clone()));
        if let Some(path) = &self.full_output_path {
            map.insert("fullOutputPath".to_owned(), Value::String(path.clone()));
        }
        Value::Object(map)
    }
}

/// `McpOutputSaver` (tools.ts:71): data plus a dotted extension → path.
#[derive(Debug, Clone)]
pub enum McpOutputData {
    Text(String),
    Binary(Vec<u8>),
}

pub type McpOutputSaver = Arc<dyn Fn(&McpOutputData, &str) -> Result<String, String> + Send + Sync>;

/// `saveToTempFile` (tools.ts:75): results can carry private data, so only
/// the user may read the file. Every output file goes through the shared
/// helper (`writeOutputFile`, output-files.ts:23-27).
pub fn save_to_temp_file(data: &McpOutputData, extension: &str) -> Result<String, String> {
    let bytes = match data {
        McpOutputData::Text(text) => text.as_bytes(),
        McpOutputData::Binary(bytes) => bytes.as_slice(),
    };
    crate::utils::output_files::write_output_file("rpi-mcp", extension, bytes)
        .map(|path| path.display().to_string())
        .map_err(|error| error.to_string())
}

/// `createMcpToolName` (tools.ts:86): `mcp__<server>__<tool>`, everything
/// but `[A-Za-z0-9_]` replaced by `_`, hash-suffixed when too long or taken.
pub fn create_mcp_tool_name(server: &str, tool: &str, is_taken: impl Fn(&str) -> bool) -> String {
    rpi_mcp::create_mcp_tool_name(server, tool, is_taken)
}

fn text_of(content: &[ToolResultContent]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ToolResultContent::Text(text) => Some(text.text.as_str()),
            ToolResultContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `CONTENT_BLOCK_SCHEMA` (tools.ts:106-117): MCP content blocks as one
/// compact type with the fields scripts read most.
fn content_block_schema() -> Value {
    json!({
        // Code mode's `api()` declares a titled type once per answer instead
        // of repeating it in every signature (result-schema.ts:11 @ v1.10.0).
        "title": "McpContent",
        "type": "object",
        "properties": {
            "type": {"enum": ["text", "image", "audio", "resource_link", "resource"]},
            "text": {"type": "string"},
            "data": {"type": "string"},
            "mimeType": {"type": "string"},
        },
        "required": ["type"],
        "additionalProperties": true,
    })
}

/// Keywords whose values are data, so a `$ref` key in them is not a
/// reference (result-schema.ts:47 at Pi v1.10.0; `tools.ts:119-124`
/// before upstream moved the schema helpers into `packages/mcp`).
const SCHEMA_DATA_KEYWORDS: [&str; 4] = ["const", "enum", "default", "examples"];
/// Keywords whose values map names to schemas, so their keys are names, not
/// keywords (result-schema.ts:50-57 at Pi v1.10.0).
const SCHEMA_MAP_KEYWORDS: [&str; 6] = [
    "properties",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
    "$defs",
    "definitions",
];

/// `relocateSchema` (result-schema.ts:64-83 at Pi v1.10.0, upstream `1acc72acd`
/// moved it from `extensions/mcp/tools.ts`): rewrite local references so they
/// resolve below `pointer` of the enclosing schema.
fn relocate_schema(schema: &Value, pointer: &str) -> Value {
    match schema {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| relocate_schema(item, pointer))
                .collect(),
        ),
        Value::Object(object) => {
            let mut relocated = Map::new();
            for (key, value) in object {
                if key == "$ref"
                    && let Some(reference) = value.as_str()
                    && (reference == "#" || reference.starts_with("#/"))
                {
                    relocated.insert(
                        key.clone(),
                        Value::String(format!("{pointer}{}", &reference[1..])),
                    );
                } else if SCHEMA_DATA_KEYWORDS.contains(&key.as_str()) {
                    relocated.insert(key.clone(), value.clone());
                } else if SCHEMA_MAP_KEYWORDS.contains(&key.as_str())
                    && let Some(map) = value.as_object()
                {
                    relocated.insert(
                        key.clone(),
                        Value::Object(
                            map.iter()
                                .map(|(name, subschema)| {
                                    (name.clone(), relocate_schema(subschema, pointer))
                                })
                                .collect(),
                        ),
                    );
                } else {
                    relocated.insert(key.clone(), relocate_schema(value, pointer));
                }
            }
            Value::Object(relocated)
        }
        other => other.clone(),
    }
}

/// `createMcpResultSchema` (result-schema.ts:28-44 at Pi v1.10.0): the `CallToolResult` scripts
/// receive (without `_meta`, which `convert_mcp_result` drops), with the
/// tool's own output schema as `structuredContent`.
pub fn create_mcp_result_schema(structured_content_schema: Option<&Value>) -> Value {
    let mut properties = Map::new();
    properties.insert(
        "content".to_owned(),
        json!({"type": "array", "items": content_block_schema()}),
    );
    // Servers may send structured content without declaring a schema for it,
    // and it may be any JSON value (#10416): an empty schema renders as
    // `unknown` instead of an object map.
    properties.insert(
        "structuredContent".to_owned(),
        structured_content_schema
            .map(|schema| relocate_schema(schema, "#/properties/structuredContent"))
            .unwrap_or_else(|| json!({})),
    );
    properties.insert("isError".to_owned(), json!({"type": "boolean"}));
    json!({
        "type": "object",
        "properties": properties,
        "required": ["content"],
        // Fields newer protocol versions add.
        "additionalProperties": true,
    })
}

/// `limitMcpContent` (tools.ts:127): keep model-facing text within
/// [`MCP_OUTPUT_MAX_BYTES`]; longer text becomes one text block in Codex's
/// truncation format plus the path of the full output; images follow it.
pub fn limit_mcp_content(
    content: Vec<ToolResultContent>,
    save_output: &McpOutputSaver,
) -> (Vec<ToolResultContent>, Option<String>) {
    let content = content
        .into_iter()
        .map(|block| match block {
            ToolResultContent::Text(text) => LlmContent::text(text.text),
            ToolResultContent::Image(image) => LlmContent::image(image.data, image.mime_type),
        })
        .collect();
    let save_output = save_output.clone();
    let shared_saver: rpi_mcp::McpOutputSaver = Arc::new(move |data, extension| {
        let data = match data {
            rpi_mcp::McpOutputData::Text(text) => McpOutputData::Text(text),
            rpi_mcp::McpOutputData::Binary(bytes) => McpOutputData::Binary(bytes),
        };
        save_output(&data, extension)
    });
    let limited = rpi_mcp::limit_mcp_content(content, Some(&shared_saver));
    let content = limited
        .content
        .into_iter()
        .map(|block| match block {
            LlmContent::Text { text } => ToolResultContent::Text(TextContent {
                text,
                text_signature: None,
            }),
            LlmContent::Image { data, mime_type } => {
                ToolResultContent::Image(ImageContent { data, mime_type })
            }
        })
        .collect();
    (content, limited.full_output_path)
}

/// `extensionOf` (tools.ts:158): the URI's dotted extension, else `.bin`.
fn extension_of(uri: &str) -> String {
    let path = url::Url::parse(uri)
        .map(|url| url.path().to_owned())
        .unwrap_or_else(|_| uri.to_owned());
    match path.rsplit_once('.') {
        Some((_, extension))
            if !extension.is_empty()
                && extension.len() <= 8
                && extension
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric()) =>
        {
            format!(".{extension}")
        }
        _ => ".bin".to_owned(),
    }
}

/// `isTextMimeType` (tools.ts:165).
fn is_text_mime_type(mime_type: Option<&str>) -> bool {
    let Some(mime_type) = mime_type else {
        return false;
    };
    let mime_type = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    mime_type.starts_with("text/")
        || mime_type == "application/json"
        || mime_type.ends_with("+json")
        || mime_type.ends_with("+xml")
}

/// `ConvertMcpResultOptions` (tools.ts:150).
#[derive(Clone, Default)]
pub struct ConvertMcpResultOptions {
    /// Saves truncated text and binary resources (default: a temp file).
    pub save_output: Option<McpOutputSaver>,
    /// Whether resource links can name `read_mcp_resource`.
    pub readable_resources: Option<bool>,
}

impl ConvertMcpResultOptions {
    fn saver(&self) -> McpOutputSaver {
        self.save_output
            .clone()
            .unwrap_or_else(|| Arc::new(save_to_temp_file))
    }
}

/// `blockToContent` (tools.ts:178): model-facing content of one block.
fn block_to_content(
    server: &str,
    block: &Value,
    options: &ConvertMcpResultOptions,
) -> Vec<ToolResultContent> {
    let block_type = block
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if block_type == "resource_link" {
        let uri = block.get("uri").and_then(Value::as_str).unwrap_or_default();
        let title = block
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| block.get("name").and_then(Value::as_str))
            .unwrap_or_default();
        let mut details: Vec<String> = Vec::new();
        if let Some(mime) = block.get("mimeType").and_then(Value::as_str) {
            details.push(mime.to_owned());
        }
        if let Some(size) = block.get("size").and_then(Value::as_u64) {
            details.push(crate::tools::truncate::format_size(size as usize));
        }
        let read = if options.readable_resources.unwrap_or(false) {
            format!(". Read it with {READ_MCP_RESOURCE_TOOL} (server \"{server}\")")
        } else {
            String::new()
        };
        let description = block
            .get("description")
            .and_then(Value::as_str)
            .map(|description| format!(": {description}"))
            .unwrap_or_default();
        let details = if details.is_empty() {
            String::new()
        } else {
            format!(" ({})", details.join(", "))
        };
        return vec![ToolResultContent::Text(TextContent {
            text: format!("[Resource {uri} \"{title}\"{details}{description}{read}]"),
            text_signature: None,
        })];
    }
    if block_type == "resource"
        && let Some(resource) = block.get("resource")
        && let Some(blob) = resource.get("blob").and_then(Value::as_str)
        && !resource
            .get("mimeType")
            .and_then(Value::as_str)
            .is_some_and(|mime| mime.starts_with("image/"))
    {
        use base64::Engine;
        let uri = resource
            .get("uri")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mime_type = resource.get("mimeType").and_then(Value::as_str);
        let Ok(data) = base64::engine::general_purpose::STANDARD.decode(blob) else {
            return Vec::new();
        };
        if is_text_mime_type(mime_type) {
            return vec![ToolResultContent::Text(TextContent {
                text: String::from_utf8_lossy(&data).into_owned(),
                text_signature: None,
            })];
        }
        let kind = format!(
            "{}, {}",
            mime_type.unwrap_or("unknown type"),
            crate::tools::truncate::format_size(data.len())
        );
        return match (options.saver())(&McpOutputData::Binary(data), &extension_of(uri)) {
            Ok(path) => vec![ToolResultContent::Text(TextContent {
                text: format!("[Binary resource {uri} ({kind}) saved to {path}]"),
                text_signature: None,
            })],
            Err(error) => vec![ToolResultContent::Text(TextContent {
                text: format!("[Binary resource {uri} ({kind}) could not be saved: {error}]"),
                text_signature: None,
            })],
        };
    }
    match block_to_llm_content(block) {
        LlmContent::Text { text } => vec![ToolResultContent::Text(TextContent {
            text,
            text_signature: None,
        })],
        LlmContent::Image { data, mime_type } => {
            vec![ToolResultContent::Image(ImageContent { data, mime_type })]
        }
    }
}

/// `toModelContent` (tools.ts:216): model-facing content of `server`'s
/// blocks, before the output limit.
pub fn to_model_content(
    server: &str,
    blocks: &[Value],
    options: &ConvertMcpResultOptions,
) -> Vec<ToolResultContent> {
    blocks
        .iter()
        .flat_map(|block| block_to_content(server, block, options))
        .collect()
}

/// `convertMcpResult` (tools.ts:224): `isError` results become error
/// results that keep the structured result.
pub fn convert_mcp_result(
    server: &str,
    tool: &str,
    result: &CallToolResult,
    options: &ConvertMcpResultOptions,
) -> AgentToolResult {
    let mut converted: Vec<ToolResultContent> = if !result.content.is_empty() {
        to_model_content(server, &result.content, options)
    } else {
        rpi_mcp::to_llm_content(result)
            .into_iter()
            .map(|block| match block {
                LlmContent::Text { text } => ToolResultContent::Text(TextContent {
                    text,
                    text_signature: None,
                }),
                LlmContent::Image { data, mime_type } => {
                    ToolResultContent::Image(ImageContent { data, mime_type })
                }
            })
            .collect()
    };
    if result.is_error == Some(true) && text_of(&converted).is_empty() {
        converted.push(ToolResultContent::Text(TextContent {
            text: format!("MCP tool {server}/{tool} returned an error"),
            text_signature: None,
        }));
    }
    let (content, full_output_path) = limit_mcp_content(converted, &options.saver());
    // Missing fields stay absent, as `JSON.stringify` drops `undefined`;
    // an explicit `null` structured content is sent as null (#10416).
    // Unmodelled result fields pass through like upstream's `{ ...result }`.
    let mut script_result = result.extra.clone();
    script_result.insert("content".to_owned(), json!(result.content));
    if let Some(structured) = &result.structured_content {
        script_result.insert("structuredContent".to_owned(), structured.clone());
    }
    if let Some(is_error) = result.is_error {
        script_result.insert("isError".to_owned(), Value::Bool(is_error));
    }
    let script_result = Value::Object(script_result);
    AgentToolResult {
        content,
        details: McpToolDetails {
            server: server.to_owned(),
            tool: tool.to_owned(),
            full_output_path,
        }
        .to_json(),
        structured_content: Some(script_result),
        usage: None,
        is_error: result.is_error,
        terminate: None,
    }
}

/// `toParameters` (tools.ts:263): MCP servers may omit `type`, and some
/// providers reject object schemas without `properties`.
fn to_parameters(schema: &Value) -> Value {
    Value::Object(rpi_mcp::normalize_mcp_input_schema(
        &schema.as_object().cloned().unwrap_or_default(),
    ))
}

/// `toToolAnnotations` (tools.ts:272).
fn to_tool_annotations(tool: &McpTool) -> Option<ToolAnnotations> {
    let source = tool.annotations.as_ref()?;
    let annotations = ToolAnnotations {
        read_only_hint: source.read_only_hint,
        destructive_hint: source.destructive_hint,
        idempotent_hint: source.idempotent_hint,
        open_world_hint: source.open_world_hint,
    };
    if annotations.read_only_hint.is_none()
        && annotations.destructive_hint.is_none()
        && annotations.idempotent_hint.is_none()
        && annotations.open_world_hint.is_none()
    {
        return None;
    }
    Some(annotations)
}

/// `McpToolCaller` (tools.ts:80): the connection seam a tool definition
/// calls through.
#[async_trait::async_trait]
pub trait McpToolCaller: Send + Sync {
    async fn call_tool(
        &self,
        name: &str,
        args: Value,
        options: McpCallOptions,
    ) -> Result<CallToolResult, McpError>;
}

/// Looks up the connection a tool definition calls through.
pub type McpClientLookup = Arc<
    dyn Fn() -> futures::future::BoxFuture<'static, Result<Arc<dyn McpToolCaller>, String>>
        + Send
        + Sync,
>;

/// Progress callback a tool call forwards to the UI.
pub type ProgressCallback = Arc<dyn Fn(&ProgressNotification) + Send + Sync>;

/// `McpRequestOptions` subset the tool passes through.
#[derive(Clone, Default)]
pub struct McpCallOptions {
    pub signal: Option<tokio_util::sync::CancellationToken>,
    pub timeout_ms: Option<u64>,
    pub on_progress: Option<ProgressCallback>,
}

/// `createMcpToolDefinition` (tools.ts:279).
pub struct CreateMcpToolOptions {
    pub server: String,
    pub tool: McpTool,
    pub name: String,
    pub exposure: McpExposure,
    pub namespace: ToolNamespace,
    pub timeout_ms: u64,
    pub get_client: McpClientLookup,
    pub readable_resources: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

fn format_tool_call(label: &str, args: &Value, expanded: bool) -> String {
    if expanded {
        let mut lines = vec![label.to_owned()];
        if let Some(map) = args.as_object()
            && !map.is_empty()
        {
            for (key, value) in map {
                lines.push(format!("  {key}: {value}"));
            }
        }
        return lines.join("\n");
    }
    match args.as_object() {
        Some(map) if !map.is_empty() => {
            let pairs: Vec<String> = map
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
            format!("{label} ({})", pairs.join(", "))
        }
        _ => label.to_owned(),
    }
}

fn text_component(text: String) -> ComponentTree {
    json!({"type": "text", "props": {"text": text}})
}

/// `createMcpToolRenderers` (tools.ts:298 @ b4afdddf, #10285): the
/// render slice of one MCP tool. Used both as the registered tool's own
/// renderers and by the extension's `registerToolRenderer` resolver, so a
/// resumed session renders calls to `mcp__<server>__<tool>` before the
/// server connected.
pub fn create_mcp_tool_renderers(server: &str, tool: &str) -> ToolRenderers {
    let render_label = format!("{server}/{tool}");
    ToolRenderers {
        render_shell: None,
        render_call: Some(Arc::new(move |context: ToolRenderContext| {
            Ok(text_component(format_tool_call(
                &render_label,
                &context.args,
                context.expanded,
            )))
        })),
        render_result: Some(Arc::new(
            move |result: AgentToolResult,
                  render: ToolRenderResultOptions,
                  _context: ToolRenderContext| {
                let output = text_of(&result.content);
                if output.trim().is_empty() {
                    return Ok(json!({"type": "column", "children": []}));
                }
                let output = output.replace('\t', "    ");
                let style = if result.is_error == Some(true) {
                    "error"
                } else {
                    "toolOutput"
                };
                let mut children: Vec<ComponentTree> = Vec::new();
                if render.expanded {
                    children.push(json!({
                        "type": "text",
                        "props": {"text": output, "fg": style},
                    }));
                } else {
                    // Limit wrapped lines, not logical ones: MCP results are
                    // often one long JSON line (tools.ts @ 0582d9c11).
                    children.push(json!({
                        "type": "visualPreview",
                        "props": {
                            "text": output,
                            "fg": style,
                            "maxVisualLines": OUTPUT_PREVIEW_LINES,
                            "keep": "start",
                            "hint": "... ({hidden} more lines)",
                        },
                    }));
                }
                if let Some(path) = result.details.get("fullOutputPath").and_then(Value::as_str) {
                    children.push(json!({
                        "type": "text",
                        "props": {"text": format!("Full output: {path}"), "fg": "muted"},
                    }));
                }
                Ok(json!({"type": "column", "children": children}))
            },
        )),
    }
}

/// `createMcpToolDefinition`: the host [`ToolDefinition`] for one MCP tool.
pub fn create_mcp_tool_definition(options: CreateMcpToolOptions) -> ToolDefinition {
    let server = options.server.clone();
    let tool_name = options.tool.name.clone();
    let label = format!("{server}/{tool_name}");
    let title = options.tool.title.clone().or_else(|| {
        options
            .tool
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.title.clone())
    });
    let description = options
        .tool
        .description
        .clone()
        .filter(|description| !description.trim().is_empty())
        .map(|description| description.trim().to_owned())
        .or_else(|| title.clone())
        .unwrap_or_else(|| format!("MCP tool {tool_name} from server {server}"));
    let annotations = to_tool_annotations(&options.tool);
    let parameters = to_parameters(&options.tool.input_schema);
    let output_schema = create_mcp_result_schema(options.tool.output_schema.as_ref());
    let exposure = options.exposure;
    let namespace = options.namespace.clone();
    let timeout_ms = options.timeout_ms;
    let get_client = options.get_client.clone();
    let readable_resources = options.readable_resources.clone();
    let tool_id = tool_name.clone();
    // The registered tool's renderers are the same slice the extension's
    // `registerToolRenderer` resolver produces (#10285).
    let renderers = create_mcp_tool_renderers(&server, &tool_name);

    ToolDefinition {
        name: options.name,
        label: label.clone(),
        description,
        prompt_snippet: None,
        prompt_guidelines: None,
        parameters,
        constrained_sampling: None,
        output_schema: Some(output_schema),
        exposure: exposure.to_tool_exposure(),
        namespace: Some(namespace),
        annotations,
        default_active: None,
        prepare_loadout: None,
        reaches_tools: None,
        render_shell: renderers.render_shell,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(move |mut request: ToolExecuteRequest, _context| {
            let get_client = get_client.clone();
            let tool_id = tool_id.clone();
            let server = server.clone();
            let signal = request.signal.clone();
            let params = request.params.clone();
            let on_update = request.on_update.take();
            let readable_resources = readable_resources.clone();
            Box::pin(async move {
                let connection = get_client().await?;
                let on_progress: Option<ProgressCallback> = on_update.map(|callback| {
                    let server = server.clone();
                    let tool_id = tool_id.clone();
                    Arc::new(move |progress: &ProgressNotification| {
                        let total = progress
                            .total
                            .map(|total| format!("/{total}"))
                            .unwrap_or_default();
                        let text = progress
                            .message
                            .clone()
                            .unwrap_or_else(|| format!("Progress {}{total}", progress.progress));
                        callback(AgentToolResult {
                            content: vec![ToolResultContent::Text(TextContent {
                                text,
                                text_signature: None,
                            })],
                            details: McpToolDetails {
                                server: server.clone(),
                                tool: tool_id.clone(),
                                full_output_path: None,
                            }
                            .to_json(),
                            structured_content: None,
                            usage: None,
                            is_error: None,
                            terminate: None,
                        });
                    }) as Arc<dyn Fn(&ProgressNotification) + Send + Sync>
                });
                let result = connection
                    .call_tool(
                        &tool_id,
                        if params.is_null() { json!({}) } else { params },
                        McpCallOptions {
                            signal: Some(signal),
                            timeout_ms: Some(timeout_ms),
                            on_progress,
                        },
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                let readable = readable_resources
                    .as_ref()
                    .map(|readable| readable())
                    .unwrap_or(false);
                Ok(convert_mcp_result(
                    &server,
                    &tool_id,
                    &result,
                    &ConvertMcpResultOptions {
                        save_output: None,
                        readable_resources: Some(readable),
                    },
                ))
            })
        }),
        render_call: renderers.render_call,
        render_result: renderers.render_result,
    }
}

/// Whether a registered tool definition has the given MCP namespace.
pub fn definition_namespace(definition: &ToolDefinition) -> Option<&str> {
    definition
        .namespace
        .as_ref()
        .map(|namespace| namespace.name.as_str())
}

/// Exposure a tool definition carries.
pub fn definition_exposure(definition: &ToolDefinition) -> ToolExposure {
    definition.exposure
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn result_schema_titles_the_content_block_mcp_content() {
        let schema = create_mcp_result_schema(None);
        assert_eq!(
            schema["properties"]["content"]["items"]["title"],
            "McpContent"
        );
        assert_eq!(content_block_schema()["title"], "McpContent");
    }

    #[test]
    fn names_sanitize_and_hash() {
        assert_eq!(
            create_mcp_tool_name("dev-radius", "read", |_| false),
            "mcp__dev_radius__read"
        );
        assert_eq!(
            create_mcp_tool_name("s", "a-b.c", |_| false),
            "mcp__s__a_b_c"
        );
        let taken = create_mcp_tool_name("s", "read", |_| true);
        assert!(taken.starts_with("mcp__s__read_"));
        assert_eq!(taken.len(), "mcp__s__read".len() + 1 + 8);
        let long = create_mcp_tool_name("s", &"x".repeat(100), |_| false);
        assert_eq!(long.len(), rpi_mcp::MAX_TOOL_NAME_LENGTH);
    }

    #[test]
    fn truncation_keeps_head_and_tail_and_saves_the_full_text() {
        let saved: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let saver: McpOutputSaver = {
            let saved = saved.clone();
            Arc::new(move |data, extension| {
                let McpOutputData::Text(text) = data else {
                    return Err("expected text".to_owned());
                };
                saved.lock().unwrap().push(format!("{text}::{extension}"));
                Ok("/tmp/full.txt".to_owned())
            })
        };
        let big = "a".repeat(MCP_OUTPUT_MAX_BYTES + 100);
        let (content, path) = limit_mcp_content(
            vec![ToolResultContent::Text(TextContent {
                text: big.clone(),
                text_signature: None,
            })],
            &saver,
        );
        assert_eq!(path.as_deref(), Some("/tmp/full.txt"));
        let text = text_of(&content);
        assert!(text.contains("chars truncated"), "{text}");
        assert!(text.contains("[Full output: /tmp/full.txt"), "{text}");
        assert_eq!(saved.lock().unwrap().len(), 1);

        let short = "hello".to_owned();
        let (content, path) = limit_mcp_content(
            vec![ToolResultContent::Text(TextContent {
                text: short.clone(),
                text_signature: None,
            })],
            &saver,
        );
        assert!(path.is_none());
        assert_eq!(text_of(&content), short);
    }

    #[test]
    fn converts_results_and_keeps_structured_content() {
        let result = CallToolResult {
            content: vec![json!({"type": "text", "text": "ok"})],
            structured_content: Some(json!({"count": 3})),
            is_error: Some(true),
            meta: Some(json!({"ignored": true})),
            extra: json!({"serverTime": 3})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        };
        let converted = convert_mcp_result("s", "t", &result, &ConvertMcpResultOptions::default());
        assert_eq!(converted.is_error, Some(true));
        let structured = converted.structured_content.clone().unwrap();
        assert_eq!(structured["structuredContent"], json!({"count": 3}));
        assert_eq!(structured["serverTime"], 3, "extra fields pass through");
        assert!(structured.get("_meta").is_none());
        assert!(text_of(&converted.content).contains("ok"));
        assert_eq!(
            converted.details.get("server").and_then(Value::as_str),
            Some("s")
        );

        // #10416: arrays, primitives and null reach scripts unchanged, and a
        // missing field stays absent instead of becoming null.
        for structured in [json!([{"id": 1}]), json!("text"), json!(3), Value::Null] {
            let result = CallToolResult {
                content: vec![],
                structured_content: Some(structured.clone()),
                is_error: None,
                meta: None,
                extra: Default::default(),
            };
            let converted =
                convert_mcp_result("s", "t", &result, &ConvertMcpResultOptions::default());
            let script = converted.structured_content.unwrap();
            assert_eq!(script["structuredContent"], structured);
            assert!(
                script.get("isError").is_none(),
                "missing isError stays absent"
            );
        }
        let missing = CallToolResult {
            content: vec![],
            structured_content: None,
            is_error: None,
            meta: None,
            extra: Default::default(),
        };
        let converted = convert_mcp_result("s", "t", &missing, &ConvertMcpResultOptions::default());
        let script = converted.structured_content.unwrap();
        assert!(script.get("structuredContent").is_none());
        assert!(script.get("isError").is_none());
    }

    #[test]
    fn mcp_result_schema_keeps_content_types_and_relocates_local_references() {
        let structured = json!({
            "type": "object",
            "properties": {
                "hit": {"type": "boolean"},
                "root": {"$ref": "#"},
                "item": {"$ref": "#/$defs/Item"},
            },
            "required": ["hit"],
            "$defs": {"Item": {"type": "string"}},
        });
        let schema = create_mcp_result_schema(Some(&structured));
        assert_eq!(
            schema["properties"]["content"]["items"]["properties"]["type"]["enum"],
            json!(["text", "image", "audio", "resource_link", "resource"])
        );
        assert_eq!(
            schema["properties"]["content"]["items"]["properties"]["mimeType"]["type"],
            "string"
        );
        assert_eq!(
            schema["properties"]["structuredContent"]["properties"]["root"]["$ref"],
            "#/properties/structuredContent"
        );
        assert_eq!(
            schema["properties"]["structuredContent"]["properties"]["item"]["$ref"],
            "#/properties/structuredContent/$defs/Item"
        );
        assert_eq!(
            schema["properties"]["structuredContent"]["$defs"]["Item"]["type"],
            "string"
        );
        assert!(schema["properties"].get("_meta").is_none());
        assert_eq!(schema["additionalProperties"], true);
        // The relocated references resolve against the result schema root.
        let rendered = rpi_codemode::schema_to_type(&schema, None);
        assert!(rendered.contains("hit: boolean"), "{rendered}");
        assert!(
            !rendered.contains("item?: unknown"),
            "local reference lost: {rendered}"
        );
    }

    #[test]
    fn resource_links_name_the_read_tool() {
        let blocks = vec![json!({
            "type": "resource_link",
            "uri": "file:///x",
            "name": "x",
            "size": 2048,
        })];
        let content = to_model_content(
            "docs",
            &blocks,
            &ConvertMcpResultOptions {
                save_output: None,
                readable_resources: Some(true),
            },
        );
        let text = text_of(&content);
        assert!(
            text.contains("Read it with read_mcp_resource (server \"docs\")"),
            "{text}"
        );
        assert!(text.contains("2.0KB"), "{text}");
        let content = to_model_content(
            "docs",
            &blocks,
            &ConvertMcpResultOptions {
                save_output: None,
                readable_resources: Some(false),
            },
        );
        assert!(!text_of(&content).contains("read_mcp_resource"));
    }

    #[test]
    fn parameters_default_to_object_with_properties() {
        let parameters = to_parameters(&json!({"properties": {"a": {"type": "string"}}}));
        assert_eq!(parameters["type"], "object");
        let parameters = to_parameters(&json!({}));
        assert_eq!(parameters["properties"], json!({}));
    }
}
