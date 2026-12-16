//! What the model reads about code mode (port of
//! `packages/durable/src/codemode/describe.ts` @ `23b38e60`, v1.10.0; first
//! ported @ `b4afdddf`, v1.5.2).
//!
//! The module carries the fixed tool description, the shared declaration
//! rendering from `rpi-codemode`, the `codemode` prompt section, namespace
//! grouping, and the discovery catalog a sandbox answers `api()` and the other
//! discovery globals from. `rpi-durable` depends on `rpi-codemode` with
//! `default-features = false`, sharing the pure Rust discovery/naming/ranking
//! layer without wasmtime (ADR-0054 decision 8).

use std::collections::{BTreeMap, HashSet};

use rpi_codemode::discovery::{
    CODEMODE_DESCRIPTION, DiscoveryCatalog, DiscoveryNamespace, DiscoveryTool,
    codemode_section as render_codemode_section, offered_tools_line,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[cfg(test)]
use std::sync::Arc;

use crate::harness::types::{Agent, Extension, ToolRegistration};

use super::models::{CODEMODE_INTERNAL_PREFIX, MODELS_DESCRIPTION};

/// Default token budget of the tool declarations in the `codemode` section:
/// none, so the section lists namespaces and tool names, and scripts look up
/// APIs with `api()`.
pub const DEFAULT_CODEMODE_INLINE_BUDGET: usize = 0;
/// Default result count of `searchTools()`.
pub const DEFAULT_SEARCH_LIMIT: usize = 8;

pub use rpi_codemode::declarations::schema_to_type;
pub use rpi_codemode::to_codemode_identifier;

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
            hidden: tool.name().starts_with(CODEMODE_INTERNAL_PREFIX),
        }
    }
}

/// The code mode tool's fixed description: the script environment and its
/// globals, the same for every conversation.
pub fn codemode_description(models: bool) -> String {
    if models {
        format!("{CODEMODE_DESCRIPTION}\n\n{MODELS_DESCRIPTION}")
    } else {
        CODEMODE_DESCRIPTION.to_string()
    }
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

fn declaration_info(declaration: &CodemodeDeclaration) -> rpi_codemode::CodemodeToolInfo {
    rpi_codemode::CodemodeToolInfo {
        name: declaration.name.clone(),
        description: Some(declaration.description.clone()),
        input_schema: Some(declaration.input_schema.clone()),
        output_schema: Some(declaration.output_schema.clone()),
        signature: None,
    }
}

fn declaration_tool(declaration: &CodemodeDeclaration, namespace: Option<String>) -> DiscoveryTool {
    DiscoveryTool {
        name: declaration.name.clone(),
        description: Some(declaration.description.clone()),
        input_schema: Some(declaration.input_schema.clone()),
        output_schema: Some(declaration.output_schema.clone()),
        namespace,
    }
}

/// `sampleOf`: a tool's description and a TypeScript declaration.
pub fn sample_of(tool: &ToolRegistration) -> String {
    rpi_codemode::render_tool_sample(&declaration_info(&declaration_of(tool)))
}

/// What `api()` and the other discovery globals answer from for `agent`: the
/// tools its scripts can call, each in its extension's namespace, and the
/// namespaces its extensions declare.
pub fn discovery_catalog(agent: &Agent) -> DiscoveryCatalog {
    let namespaces = namespaces_of(&agent.extensions);
    DiscoveryCatalog {
        tools: agent
            .callable
            .iter()
            .filter(|tool| !tool.name().starts_with(CODEMODE_INTERNAL_PREFIX))
            .map(|tool| {
                let namespace = namespaces
                    .get(tool.name())
                    .map(|namespace| namespace.name.clone());
                declaration_tool(&declaration_of(tool), namespace)
            })
            .collect(),
        namespaces: declared_namespaces(&agent.extensions)
            .into_iter()
            .map(discovery_namespace)
            .collect(),
    }
}

fn discovery_namespace(namespace: crate::harness::types::ToolNamespace) -> DiscoveryNamespace {
    DiscoveryNamespace {
        name: namespace.name,
        description: Some(namespace.description),
        instructions: namespace.instructions,
        aliases: Vec::new(),
        pending: namespace.pending == Some(true),
    }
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
            if let Some(namespace) = tool.namespace.as_ref().or(extension.namespace.as_ref()) {
                namespaces.insert(tool.name().to_string(), namespace.clone());
            }
        }
    }
    namespaces
}

/// The namespaces the extensions declare, by name (the first declaration of a
/// name wins), sorted by name.
pub use crate::harness::namespaces::declared_namespaces;

/// The `codemode` section: what the `offered` tools (offered to the model,
/// callable by scripts too) resolve to in scripts when that is not their text,
/// which their declarations do not say (see `offered_tools_line`); then the
/// names of the `tools` scripts can call that have no namespace, then every
/// namespace the selected `extensions` declare, by name, one line each with its
/// description, and tool declarations as far as `budget` allows. The text
/// changes only with the namespaces and the tools. `None` without any of them.
pub fn codemode_section(
    tools: &[ToolRegistration],
    extensions: &[std::sync::Arc<Extension>],
    budget: usize,
    offered: &[ToolRegistration],
) -> Option<String> {
    let namespaces = namespaces_of(extensions);
    let catalog = DiscoveryCatalog {
        tools: tools
            .iter()
            .map(|tool| {
                let namespace = namespaces
                    .get(tool.name())
                    .map(|namespace| namespace.name.clone());
                declaration_tool(&declaration_of(tool), namespace)
            })
            .collect(),
        namespaces: declared_namespaces(extensions)
            .into_iter()
            .map(discovery_namespace)
            .collect(),
    };
    let offered_tools: Vec<DiscoveryTool> = offered
        .iter()
        .map(|tool| declaration_tool(&declaration_of(tool), None))
        .collect();
    let offered_line = offered_tools_line(&offered_tools);
    let section = render_codemode_section(&catalog, budget as i64, &HashSet::new());
    match (offered_line, section) {
        (Some(line), Some(section)) => Some(format!("{line}\n{section}")),
        (Some(line), None) => Some(line),
        (None, Some(section)) => Some(section),
        (None, None) => None,
    }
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
        let catalog = DiscoveryCatalog {
            tools: self
                .visible_tools()
                .map(|tool| DiscoveryTool {
                    name: tool.name.clone(),
                    description: Some(tool.description.clone()),
                    input_schema: None,
                    output_schema: None,
                    namespace: self
                        .namespace_for(&tool.name)
                        .map(|namespace| namespace.name.clone()),
                })
                .collect(),
            namespaces: self
                .namespaces
                .iter()
                .map(|namespace| DiscoveryNamespace {
                    name: namespace.name.clone(),
                    description: Some(namespace.description.clone()),
                    instructions: namespace.instructions.clone(),
                    aliases: Vec::new(),
                    pending: false,
                })
                .collect(),
        };
        let within: Option<Vec<DiscoveryNamespace>> = filter.map(|namespace| {
            vec![DiscoveryNamespace {
                name: namespace.name.clone(),
                description: Some(namespace.description.clone()),
                instructions: namespace.instructions.clone(),
                aliases: Vec::new(),
                pending: false,
            }]
        });
        rpi_codemode::discovery::search_catalog(&catalog, query, limit, within.as_deref())
            .into_iter()
            .map(|tool| {
                json!({
                    "name": to_codemode_identifier(&tool.name),
                    "description": tool.description.clone().unwrap_or_default(),
                })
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
            namespace: None,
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
            pending: None,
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
            &[],
        )
        .unwrap();
        assert!(section.contains("### `read`\nRead a file."));
        assert!(section.contains("read(args: "));
        assert!(section.contains("- mcp__github: GitHub MCP server"));
        // Instructions only through describeNamespace().
        assert!(!section.contains("owner/name"));
        assert!(
            section.find("### `read`").unwrap() < section.find("- mcp__github").unwrap(),
            "{section}"
        );
        assert!(
            section.find("- mcp__github").unwrap() < section.find("### `list_issues`").unwrap(),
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
            &[],
        )
        .unwrap();
        assert!(section.contains("- mcp__github: GitHub MCP server"));
        assert!(
            codemode_section(&[], &[extension("coding", Vec::new(), None)], 3000, &[]).is_none()
        );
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
            &[],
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
            &[],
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
        let section = codemode_section(&tools, &extensions, 400, &[]).unwrap();
        assert!(section.contains("### `read`"));
        assert!(section.contains("- mcp__github: GitHub MCP server"));
        assert!(!section.contains("tool29"));
    }
    fn agent_with(tools: Vec<ToolRegistration>, namespace: ToolNamespace) -> Agent {
        Agent {
            model: None,
            thinking_level: rpi_ai::types::ModelThinkingLevel::Off,
            extensions: vec![Arc::new(Extension {
                name: "tools".to_string(),
                namespace: Some(namespace),
                tools: tools.clone(),
                ..Extension::default()
            })],
            tools: Vec::new(),
            callable: tools,
            deferred: Vec::new(),
            sections: Vec::new(),
            instructions: None,
            cwd: None,
            max_turns: None,
            compaction: None,
        }
    }

    #[test]
    fn default_inline_budget_is_zero_and_discovery_catalog_maps_tools_and_pending_namespaces() {
        assert_eq!(DEFAULT_CODEMODE_INLINE_BUDGET, 0);
        let mut namespace = github();
        namespace.pending = Some(true);
        let tool = tool("mcp__github__search_issues", "Search issues.");
        let agent = agent_with(vec![tool.clone()], namespace);
        let catalog = discovery_catalog(&agent);
        assert_eq!(catalog.tools.len(), 1);
        assert_eq!(catalog.tools[0].name, "mcp__github__search_issues");
        assert_eq!(catalog.tools[0].namespace.as_deref(), Some("mcp__github"));
        assert_eq!(catalog.namespaces.len(), 1);
        assert_eq!(catalog.namespaces[0].name, "mcp__github");
        assert!(catalog.namespaces[0].pending);
        assert_eq!(
            crate::harness::namespaces::pending_namespaces(&agent.extensions),
            vec!["mcp__github".to_string()]
        );
    }

    #[test]
    fn codemode_section_includes_the_offered_tools_line_and_no_declarations_by_default() {
        let mut offered = tool("read", "Read a file.");
        offered.structured_output_schema = Some(json!({
            "type": "object",
            "properties": { "content": { "type": "string" } },
            "required": ["content"]
        }));
        let other = tool("mcp__github__search_issues", "Search issues.");
        let section = codemode_section(
            &[other],
            &[extension("github", Vec::new(), Some(github()))],
            DEFAULT_CODEMODE_INLINE_BUDGET,
            &[offered],
        )
        .expect("section");
        assert!(
            section.contains("In scripts, the tools you are offered resolve to text, except:"),
            "{section}"
        );
        assert!(section.contains("`tools.read()` to"), "{section}");
        assert!(section.contains("mcp__github"), "{section}");
        assert!(section.contains("mcp__github__search_issues"), "{section}");
        assert!(
            !section.contains("### `"),
            "no declarations at budget 0: {section}"
        );
    }

    #[test]
    fn search_tools_ignores_the_namespace_description_when_filtered_to_that_namespace() {
        let catalog = CodemodeCatalog::new(
            vec![
                CodemodeToolInfo {
                    name: "mcp__github__search_issues".to_string(),
                    js_name: "mcp__github__search_issues".to_string(),
                    description: "Search issues.".to_string(),
                    hidden: false,
                },
                CodemodeToolInfo {
                    name: "read_file".to_string(),
                    js_name: "read_file".to_string(),
                    description: "Read a file.".to_string(),
                    hidden: false,
                },
            ],
            vec![CodemodeNamespaceInfo {
                name: "mcp__github".to_string(),
                description: "deployment pipeline telemetry".to_string(),
                instructions: Some("Use deployment credentials.".to_string()),
                tools: vec!["mcp__github__search_issues".to_string()],
            }],
        );
        assert!(
            catalog
                .search("deployment", 8, Some("mcp__github"))
                .is_empty(),
            "the namespace's own description must not match every tool in it"
        );
        assert_eq!(
            catalog.search("issue", 8, Some("mcp__github"))[0]["name"],
            json!("mcp__github__search_issues")
        );
    }
}
