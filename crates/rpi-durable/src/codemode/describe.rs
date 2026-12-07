//! What the model reads about code mode (port of
//! `packages/durable/src/codemode/describe.ts` @ `fb0fe823`,
//! v1.7.0; first ported @ `b4afdddf`, v1.5.2).
//!
//! The module carries the fixed tool description, the deterministic
//! TypeScript-style declaration rendering used by the `codemode` prompt
//! section, namespace grouping, and the tool catalog a sandbox's
//! `searchTools()`/`describeTool()`/`describeNamespace()` answer from.
//!
//! The upstream renderer lives in `@earendil-works/pi-codemode/declarations`;
//! rpi-durable cannot depend on the QuickJS runtime, so [`schema_to_type`]
//! renders a compact, deterministic declaration instead. It covers the JSON
//! Schema shapes the harness tools use; unknown constructs become `unknown`.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use std::collections::BTreeMap;
#[cfg(test)]
use std::sync::Arc;

use crate::harness::types::{Extension, ToolRegistration};
use crate::search::{SearchDocument, rank_documents};

use super::models::MODELS_DESCRIPTION;

/// Default token budget of the tool declarations in the `codemode` section.
pub const DEFAULT_CODEMODE_INLINE_BUDGET: usize = 3000;
/// Characters per token when estimating the cost of a tool section.
const CHARS_PER_TOKEN: usize = 4;
/// Default result count of `searchTools()`.
pub const DEFAULT_SEARCH_LIMIT: usize = 8;

const DESCRIPTION_INTRO: &str = "Run JavaScript that calls other tools. The input is raw JavaScript (not JSON, no code fence), run as an async function body in a QuickJS sandbox: top-level `await` and `return` work. No Node, file system, network, or timers.\n- `await tools.<name>({ ...args })` resolves to a string, or an object if the tool's declaration says so, and rejects with an Error on failure. A tool whose declaration returns an object resolves on failure too when it returned that object; check its fields. Calls still running when the script ends are cancelled.\n- The script survives a restart: it resumes where it was, without running finished calls again.\n- Optional first line: `// @options: {\"max_output_tokens\": 10000, \"timeout_ms\": 60000}`";

/// `toCodemodeIdentifier`: characters invalid in a JavaScript identifier become
/// `_`; the first character must be a letter, `_`, or `$`.
pub fn to_codemode_identifier(name: &str) -> String {
    let mut identifier = String::with_capacity(name.len());
    for character in name.chars() {
        let valid = if identifier.is_empty() {
            character.is_ascii_alphabetic() || character == '_' || character == '$'
        } else {
            character.is_ascii_alphanumeric() || character == '_' || character == '$'
        };
        identifier.push(if valid { character } else { '_' });
    }
    if identifier.is_empty() {
        identifier.push('_');
    }
    identifier
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One tool as scripts see it: `tools.<jsName>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeToolInfo {
    /// Raw tool name.
    pub name: String,
    /// Identifier scripts use.
    pub js_name: String,
    /// The tool's description and declaration, as `sampleOf` renders it.
    pub description: String,
    /// The tool declares a structured-output schema.
    #[serde(default, skip_serializing_if = "is_false")]
    pub structured: bool,
    /// An internal tool of this extension; never listed to scripts.
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
}

/// One namespace in start data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeNamespaceInfo {
    /// Namespace name.
    pub name: String,
    /// One-line description.
    pub description: String,
    /// Longer instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Raw names of the tools in this namespace.
    #[serde(default)]
    pub tools: Vec<String>,
}

/// One global in start data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeGlobalInfo {
    /// Global name, such as `searchTools` or `models.getModelsOfType`.
    pub name: String,
    /// Whether the sandbox exposes it as a spread namespace object.
    #[serde(default, skip_serializing_if = "is_false")]
    pub spread: bool,
}

/// What a script sees of a tool: its declaration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeDeclaration {
    /// Raw tool name.
    pub name: String,
    /// Description.
    pub description: String,
    /// Input JSON Schema.
    pub input_schema: Value,
    /// Output JSON Schema; `{ "type": "string" }` without one.
    pub output_schema: Value,
}

impl CodemodeToolInfo {
    /// The tool catalog entry for one registration.
    pub fn of(tool: &ToolRegistration) -> Self {
        Self {
            name: tool.name().to_string(),
            js_name: to_codemode_identifier(tool.name()),
            description: sample_of(tool),
            structured: tool.structured_output_schema.is_some(),
            hidden: tool
                .name()
                .starts_with(super::models::CODEMODE_INTERNAL_PREFIX),
        }
    }
}

/// The code mode tool's fixed description: the script environment and its
/// globals.
pub fn codemode_description(models: bool) -> String {
    let globals = [
        "Globals:",
        "- `text(value)`, `image(dataUrlOrImageBlock)`, `console.log(...)`, and top-level `return` add output; `exit()` ends the script. With several text items, each starts with a `==> text N/M <==` line, and `console` lines follow the other output in one `<console_output>` block. `image()` also saves the image to a temp file and the result names its path.",
        "- `store(key, value)` and `load(key)` keep JSON values across codemode calls.",
        "- `ALL_TOOLS`, `await searchTools(query, { limit?, namespace? })`, `await describeTool(name)`, `await describeNamespace(name)`: find tools the `codemode` section does not list.",
    ];
    let mut sections = vec![DESCRIPTION_INTRO.to_string(), globals.join("\n")];
    if models {
        sections.push(MODELS_DESCRIPTION.to_string());
    }
    sections.push(
        "The `codemode` section of the system prompt lists the tools scripts can call, by namespace, as far as space allows."
            .to_string(),
    );
    sections.join("\n\n")
}

/// `declarationOf`: a tool's name, description, and schemas.
pub fn declaration_of(tool: &ToolRegistration) -> CodemodeDeclaration {
    CodemodeDeclaration {
        name: tool.name().to_string(),
        description: tool.tool.description.clone(),
        input_schema: tool.tool.parameters.clone(),
        output_schema: tool
            .structured_output_schema
            .clone()
            .unwrap_or_else(|| json!({ "type": "string" })),
    }
}

/// `sampleOf`: a tool's description and a TypeScript declaration.
pub fn sample_of(tool: &ToolRegistration) -> String {
    let declaration = declaration_of(tool);
    let signature = render_tool_signature(&declaration);
    format!(
        "{}\n\ncodemode tool declaration:\n```ts\ndeclare const tools: {{ {signature} }};\n```",
        tool.tool.description.trim()
    )
}

fn render_tool_signature(declaration: &CodemodeDeclaration) -> String {
    format!(
        "{}(args: {}): Promise<{}>;",
        to_codemode_identifier(&declaration.name),
        schema_to_type(&declaration.input_schema, 0),
        schema_to_type(&declaration.output_schema, 0)
    )
}

/// A compact deterministic TypeScript type for a JSON Schema.
pub fn schema_to_type(schema: &Value, depth: usize) -> String {
    const MAX_DEPTH: usize = 8;
    if depth > MAX_DEPTH {
        return "unknown".to_string();
    }
    if let Some(union) = schema
        .get("anyOf")
        .or_else(|| schema.get("oneOf"))
        .and_then(Value::as_array)
    {
        let mut parts: Vec<String> = union
            .iter()
            .map(|variant| schema_to_type(variant, depth + 1))
            .collect();
        parts.sort();
        parts.dedup();
        return parts.join(" | ");
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array)
        && !values.is_empty()
    {
        return values
            .iter()
            .map(|value| match value {
                Value::String(text) => format!("{:?}", text),
                other => compact(other),
            })
            .collect::<Vec<_>>()
            .join(" | ");
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        // Local references are not expanded: the declaration stays compact and
        // deterministic, and the raw schema remains available on the tool.
        return format!("unknown /* {reference} */");
    }
    let kinds: Vec<&str> = match schema.get("type") {
        Some(Value::String(kind)) => vec![kind.as_str()],
        Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if kinds.is_empty() {
        return if schema.get("properties").is_some() {
            object_type(schema, depth)
        } else {
            "unknown".to_string()
        };
    }
    let mut parts: Vec<String> = kinds
        .into_iter()
        .map(|kind| match kind {
            "string" => "string".to_string(),
            "integer" | "number" => "number".to_string(),
            "boolean" => "boolean".to_string(),
            "null" => "null".to_string(),
            "array" => format!(
                "Array<{}>",
                schema
                    .get("items")
                    .map(|items| schema_to_type(items, depth + 1))
                    .unwrap_or_else(|| "unknown".to_string())
            ),
            "object" => object_type(schema, depth),
            _ => "unknown".to_string(),
        })
        .collect();
    parts.sort();
    parts.dedup();
    parts.join(" | ")
}

fn object_type(schema: &Value, depth: usize) -> String {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return "Record<string, unknown>".to_string();
    };
    if properties.is_empty() {
        return "Record<string, unknown>".to_string();
    }
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|values| values.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut fields: Vec<String> = properties
        .iter()
        .map(|(name, property)| {
            let optional = if required.contains(&name.as_str()) {
                ""
            } else {
                "?"
            };
            format!(
                "{}{optional}: {};",
                safe_property(name),
                schema_to_type(property, depth + 1)
            )
        })
        .collect();
    fields.sort();
    format!("{{ {} }}", fields.join(" "))
}

fn safe_property(name: &str) -> String {
    let identifier = to_codemode_identifier(name);
    if identifier == name {
        identifier
    } else {
        format!("{identifier:?}")
    }
}

fn compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "unknown".to_string())
}

/// The namespace a tool belongs to, as the extension that brings it declares
/// (upstream `ToolNamespace`; the Rust port keeps it beside the catalog).
pub use crate::harness::types::ToolNamespace;

/// The namespace of each tool the extensions bring, by tool name: its
/// extension's `namespace`. A tool several extensions name belongs to the
/// first one's (with none when the first declares none).
pub fn namespaces_of(extensions: &[std::sync::Arc<Extension>]) -> BTreeMap<String, ToolNamespace> {
    let mut namespaces = BTreeMap::new();
    let mut seen = std::collections::HashSet::new();
    for extension in extensions {
        for tool in &extension.tools {
            if !seen.insert(tool.name().to_string()) {
                continue;
            }
            if let Some(namespace) = &extension.namespace {
                namespaces.insert(tool.name().to_string(), namespace.clone());
            }
        }
    }
    namespaces
}

/// The namespaces the extensions declare, by name (the first declaration of a
/// name wins), sorted by name.
pub fn declared_namespaces(extensions: &[std::sync::Arc<Extension>]) -> Vec<ToolNamespace> {
    let mut by_name = BTreeMap::new();
    for extension in extensions {
        if let Some(namespace) = &extension.namespace
            && !by_name.contains_key(&namespace.name)
        {
            by_name.insert(namespace.name.clone(), namespace.clone());
        }
    }
    by_name.into_values().collect()
}

fn render_tool_section(tool: &ToolRegistration) -> String {
    let id = to_codemode_identifier(tool.name());
    let heading = if id == tool.name() {
        format!("### `{id}`")
    } else {
        format!("### `{id}` (`{}`)", tool.name())
    };
    format!("{heading}\n{}", sample_of(tool).trim())
}

struct CatalogEntry {
    name: String,
    section: String,
    cost: usize,
}

struct CatalogGroup {
    namespace: Option<ToolNamespace>,
    entries: Vec<CatalogEntry>,
}

/// Pick the tool sections that fit the budget: in each round every group (tools
/// without a namespace first, then namespaces by name) places its cheapest
/// remaining tool; a group whose next tool does not fit drops out while the
/// others continue. Every namespace is represented before any namespace is
/// complete.
fn select_catalog(groups: &[CatalogGroup], budget: usize) -> std::collections::HashSet<String> {
    let mut queues: Vec<Vec<CatalogEntry>> = groups
        .iter()
        .map(|group| {
            let mut entries: Vec<CatalogEntry> = group
                .entries
                .iter()
                .map(|entry| CatalogEntry {
                    name: entry.name.clone(),
                    section: entry.section.clone(),
                    cost: entry.cost,
                })
                .collect();
            entries.sort_by_key(|entry| entry.cost);
            entries
        })
        .collect();
    let mut shown = std::collections::HashSet::new();
    let mut remaining = budget;
    let mut active: Vec<usize> = (0..queues.len())
        .filter(|index| !queues[*index].is_empty())
        .collect();
    while !active.is_empty() {
        let mut next_active = Vec::new();
        for index in active {
            let Some(next) = queues[index].first() else {
                continue;
            };
            if next.cost > remaining {
                continue;
            }
            remaining -= next.cost;
            shown.insert(next.name.clone());
            queues[index].remove(0);
            if !queues[index].is_empty() {
                next_active.push(index);
            }
        }
        active = next_active;
    }
    shown
}

/// The `codemode` section: the tools scripts can call (ungrouped ones first),
/// then every namespace the selected `extensions` declare, by name, as
/// `## <name>` and its description, each followed by its tools' declarations as
/// far as the budget allows. Headers carry no counts, so the text changes only
/// with the declared tools. `None` without callable tools and namespaces.
pub fn codemode_section(
    tools: &[ToolRegistration],
    extensions: &[std::sync::Arc<Extension>],
    budget: usize,
) -> Option<String> {
    let namespaces = declared_namespaces(extensions);
    if tools.is_empty() && namespaces.is_empty() {
        return None;
    }
    let tool_namespaces = namespaces_of(extensions);
    let mut ungrouped = CatalogGroup {
        namespace: None,
        entries: Vec::new(),
    };
    let mut groups: BTreeMap<String, CatalogGroup> = namespaces
        .iter()
        .map(|namespace| {
            (
                namespace.name.clone(),
                CatalogGroup {
                    namespace: Some(namespace.clone()),
                    entries: Vec::new(),
                },
            )
        })
        .collect();
    for tool in tools {
        let namespace = tool_namespaces.get(tool.name());
        let group = match namespace {
            None => &mut ungrouped,
            Some(namespace) => groups.get_mut(&namespace.name).expect("declared"),
        };
        let section = render_tool_section(tool);
        group.entries.push(CatalogEntry {
            name: tool.name().to_string(),
            cost: section.len().div_ceil(CHARS_PER_TOKEN),
            section,
        });
    }
    let ordered: Vec<CatalogGroup> = std::iter::once(ungrouped)
        .chain(groups.into_values())
        .collect();
    let shown = select_catalog(&ordered, budget);

    let mut tool_sections: Vec<String> =
        vec!["Tools scripts can call (`await tools.<name>(args)`):".to_string()];
    if shown.len() < tools.len() {
        tool_sections
            .push("Some tools are not listed: find them with `searchTools()`.".to_string());
    }
    for group in &ordered {
        if let Some(namespace) = &group.namespace {
            tool_sections.push(format!(
                "## {}\n{}",
                namespace.name,
                namespace.description.trim()
            ));
        }
        for entry in &group.entries {
            if shown.contains(&entry.name) {
                tool_sections.push(entry.section.clone());
            }
        }
    }
    Some(tool_sections.join("\n\n"))
}

/// The catalog a sandbox answers `ALL_TOOLS`, `searchTools()`, `describeTool()`
/// and `describeNamespace()` from. Built from start data, so a replay sees what
/// the first run saw.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeCatalog {
    /// Visible and hidden tools.
    #[serde(default)]
    pub tools: Vec<CodemodeToolInfo>,
    /// Namespaces.
    #[serde(default)]
    pub namespaces: Vec<CodemodeNamespaceInfo>,
}

impl CodemodeCatalog {
    /// Build a catalog.
    pub fn new(tools: Vec<CodemodeToolInfo>, namespaces: Vec<CodemodeNamespaceInfo>) -> Self {
        Self { tools, namespaces }
    }

    /// Visible tools, in start order.
    pub fn visible_tools(&self) -> impl Iterator<Item = &CodemodeToolInfo> {
        self.tools.iter().filter(|tool| !tool.hidden)
    }

    fn namespace_for(&self, tool_name: &str) -> Option<&CodemodeNamespaceInfo> {
        self.namespaces
            .iter()
            .find(|namespace| namespace.tools.iter().any(|name| name == tool_name))
    }

    fn matches_namespace(&self, namespace: &CodemodeNamespaceInfo, query: &str) -> bool {
        namespace.name == query
            || to_codemode_identifier(&namespace.name) == to_codemode_identifier(query)
    }

    fn resolve_namespace(&self, query: &str) -> Option<&CodemodeNamespaceInfo> {
        self.namespaces
            .iter()
            .find(|namespace| self.matches_namespace(namespace, query))
    }

    /// `searchTools()`: BM25 over visible tools, optionally filtered to one
    /// namespace. Each match is `{ name, description }` with the script name.
    pub fn search(&self, query: &str, limit: usize, namespace: Option<&str>) -> Vec<Value> {
        let filter = namespace.and_then(|query| self.resolve_namespace(query));
        if namespace.is_some() && filter.is_none() {
            return Vec::new();
        }
        let mut documents: Vec<SearchDocument> = Vec::new();
        for tool in self.visible_tools() {
            let own = self.namespace_for(&tool.name);
            if let Some(filter) = filter
                && own.map(|namespace| namespace.name.as_str()) != Some(filter.name.as_str())
            {
                continue;
            }
            let namespace_text = own.map(|namespace| {
                [
                    Some(namespace.name.clone()),
                    Some(namespace.description.clone()),
                    namespace.instructions.clone(),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
            });
            documents.push(SearchDocument {
                name: tool.name.clone(),
                text: tool.description.clone(),
                namespace_text,
            });
        }
        rank_documents(query, &documents, limit)
            .into_iter()
            .filter_map(|name| {
                self.tools
                    .iter()
                    .find(|tool| tool.name == name)
                    .map(|tool| json!({ "name": tool.js_name, "description": tool.description }))
            })
            .collect()
    }

    /// `describeTool()`: the tool's description, or `None`.
    pub fn describe_tool(&self, name: &str) -> Option<Value> {
        self.visible_tools()
            .find(|tool| tool.name == name || tool.js_name == name)
            .map(|tool| Value::String(tool.description.clone()))
    }

    /// `describeNamespace()`: `{ name, description?, instructions?, tools }`.
    pub fn describe_namespace(&self, name: &str) -> Option<Value> {
        let namespace = self.resolve_namespace(name)?;
        let mut object = serde_json::Map::new();
        object.insert("name".to_string(), Value::String(namespace.name.clone()));
        object.insert(
            "description".to_string(),
            Value::String(namespace.description.clone()),
        );
        if let Some(instructions) = &namespace.instructions {
            object.insert(
                "instructions".to_string(),
                Value::String(instructions.clone()),
            );
        }
        let tools: Vec<Value> = namespace
            .tools
            .iter()
            .map(|name| Value::String(to_codemode_identifier(name)))
            .collect();
        object.insert("tools".to_string(), Value::Array(tools));
        Some(Value::Object(object))
    }

    /// `ALL_TOOLS`: every visible tool, as `{ name, jsName, description }`.
    pub fn all_tools(&self) -> Vec<Value> {
        self.visible_tools()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "jsName": tool.js_name,
                    "description": tool.description,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_matches_the_upstream_mapping() {
        assert_eq!(to_codemode_identifier("my-tool"), "my_tool");
        assert_eq!(to_codemode_identifier("9lives"), "_lives");
        assert_eq!(to_codemode_identifier(""), "_");
    }

    struct Noop;

    #[async_trait::async_trait]
    impl crate::harness::types::ToolExecute for Noop {
        async fn execute_result(
            &self,
            _args: serde_json::Map<String, Value>,
            _api: &dyn crate::harness::types::ToolExecutionApi,
            _context: &crate::chord::context::Context,
        ) -> Result<
            crate::harness::types::ToolExecutionResult,
            crate::harness::types::ToolExecuteError,
        > {
            Ok(Default::default())
        }
    }

    fn tool(name: &str, description: &str) -> ToolRegistration {
        ToolRegistration {
            tool: rpi_ai::types::Tool {
                name: name.to_string(),
                description: description.to_string(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                constrained_sampling: None,
            },
            replay: crate::harness::types::ToolReplay::Unsafe,
            execution_mode: None,
            prepare_arguments: None,
            output_limits: None,
            structured_output_schema: None,
            callers: None,
            deferred: false,
            execute: Arc::new(Noop),
        }
    }

    fn extension(
        name: &str,
        tools: Vec<ToolRegistration>,
        namespace: Option<ToolNamespace>,
    ) -> Arc<Extension> {
        Arc::new(Extension {
            name: name.to_string(),
            namespace,
            tools,
            ..Extension::default()
        })
    }

    fn github() -> ToolNamespace {
        ToolNamespace {
            name: "mcp__github".to_string(),
            description: "GitHub MCP server".to_string(),
            instructions: Some("Pass repositories as owner/name.".to_string()),
        }
    }

    #[test]
    fn a_tool_belongs_to_its_extensions_namespace_and_the_first_extension_naming_a_tool_wins() {
        let issues = tool("list_issues", "List issues.");
        let shared = tool("read", "Read a file.");
        let map = namespaces_of(&[
            extension("coding", vec![shared.clone()], None),
            extension("github", vec![issues, shared.clone()], Some(github())),
        ]);
        assert_eq!(map.get("list_issues"), Some(&github()));
        // `read` came first from an extension without a namespace: ungrouped.
        assert!(!map.contains_key("read"));
        let map = namespaces_of(&[
            extension(
                "github",
                vec![tool("list_issues", "List issues."), shared.clone()],
                Some(github()),
            ),
            extension("coding", vec![shared], None),
        ]);
        assert_eq!(map.get("read"), Some(&github()));
    }

    #[test]
    fn the_section_lists_ungrouped_tools_first_then_each_namespaces_heading_and_description_then_its_declarations()
     {
        let read = tool("read", "Read a file.");
        let issues = tool("list_issues", "List issues.");
        let section = codemode_section(
            &[read, issues],
            &[
                extension("coding", vec![tool("read", "Read a file.")], None),
                extension(
                    "github",
                    vec![tool("list_issues", "List issues.")],
                    Some(github()),
                ),
            ],
            3000,
        )
        .unwrap();
        assert!(section.contains("### `read`\nRead a file."));
        assert!(section.contains("read(args: "));
        assert!(section.contains("## mcp__github\nGitHub MCP server"));
        // Instructions only through describeNamespace().
        assert!(!section.contains("owner/name"));
        assert!(
            section.find("### `read`").unwrap() < section.find("## mcp__github").unwrap(),
            "{section}"
        );
        assert!(
            section.find("## mcp__github").unwrap() < section.find("### `list_issues`").unwrap(),
            "{section}"
        );
        assert!(section.contains("Promise<string>"));
    }

    #[test]
    fn the_section_lists_a_namespace_without_tools_and_nothing_without_tools_and_namespaces() {
        let section = codemode_section(
            &[],
            &[extension("github", Vec::new(), Some(github()))],
            3000,
        )
        .unwrap();
        assert!(section.contains("## mcp__github\nGitHub MCP server"));
        assert!(codemode_section(&[], &[extension("coding", Vec::new(), None)], 3000).is_none());
    }

    #[test]
    fn the_section_stays_identical_before_and_after_a_namespaces_deferred_tools_appear() {
        let read = tool("read", "Read a file.");
        let before = codemode_section(
            std::slice::from_ref(&read),
            &[
                extension("coding", vec![tool("read", "Read a file.")], None),
                extension("github", Vec::new(), Some(github())),
            ],
            3000,
        );
        // The server connected: its tools are installed, deferred, and
        // callable by scripts; the section's caller passes the non-deferred
        // callable tools (deferred ones are found with searchTools()).
        let mut issues = tool("list_issues", "List issues.");
        issues.deferred = true;
        let after = codemode_section(
            &[read],
            &[
                extension("coding", vec![tool("read", "Read a file.")], None),
                extension("github", vec![issues], Some(github())),
            ],
            3000,
        );
        assert_eq!(after, before);
    }

    #[test]
    fn the_section_lists_what_fits_the_budget_every_namespace_before_any_is_complete_with_no_counts()
     {
        let github_tools: Vec<ToolRegistration> = (0..30)
            .map(|index| tool(&format!("tool{index}"), &"x".repeat(200)))
            .collect();
        let read = tool("read", "Read a file.");
        let extensions = [
            extension("coding", vec![tool("read", "Read a file.")], None),
            extension("github", github_tools.clone(), Some(github())),
        ];
        let mut tools = vec![read];
        tools.extend(github_tools);
        let section = codemode_section(&tools, &extensions, 400).unwrap();
        assert!(section.contains("### `read`"));
        assert!(section.contains("Some tools are not listed: find them with `searchTools()`."));
        assert!(section.contains("## mcp__github\nGitHub MCP server"));
        assert!(!section.contains("tool29"));
        assert!(!section.contains("not listed)"));
    }
}
