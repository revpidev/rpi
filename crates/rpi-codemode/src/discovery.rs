//! Tool discovery for code mode hosts: what the model is told up front (the
//! tool's description and the `codemode` prompt section listing namespaces),
//! and the answers of the discovery globals and of a host's tool search over
//! one catalog of tools and namespaces. `api(...)` is the one scripts are told
//! about; `searchTools()`, `describeTool()` and `describeNamespace()` keep
//! answering for scripts written against them.
//!
//! `api()` answers in compact TypeScript: one line per type, parameter notes as
//! `/* ... */` comments, the first sentence of a description in lists and the
//! whole description when a tool is asked for by name. A namespace too large to
//! show whole is shown as an index of its tool names.
//!
//! Port of `packages/codemode/src/discovery.ts` @ Pi v1.10.0 (23b38e60).

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::declarations::{describe_tool_output, render_tool_sample, resolve_schema_ref};
use crate::names::to_codemode_identifier;
use crate::ranking::{SearchDocument, rank_documents, tool_search_text};
use crate::types::CodemodeToolInfo;

/// A tool in a [`DiscoveryCatalog`]: its declaration and the name of its
/// namespace (`DiscoveryTool`, discovery.ts:18-20).
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DiscoveryTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
    pub output_schema: Option<Value>,
    pub namespace: Option<String>,
}

impl DiscoveryTool {
    fn info(&self) -> CodemodeToolInfo {
        CodemodeToolInfo {
            name: self.name.clone(),
            description: self.description.clone(),
            input_schema: self.input_schema.clone(),
            output_schema: self.output_schema.clone(),
            signature: None,
        }
    }
}

/// A namespace in a [`DiscoveryCatalog`] (`DiscoveryNamespace`, discovery.ts:26-32).
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DiscoveryNamespace {
    pub name: String,
    pub description: Option<String>,
    pub instructions: Option<String>,
    pub aliases: Vec<String>,
    /// Its tools may still arrive (an MCP server connecting), so a script may
    /// call them before they are listed (`CodemodeExecuteOptions.pendingNamespaces`);
    /// while the catalog has none of them, it is listed as connecting.
    pub pending: bool,
}

impl DiscoveryNamespace {
    fn alias_names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.name.as_str()).chain(self.aliases.iter().map(String::as_str))
    }
}

/// What the discovery globals answer from: the tools a script can call and the
/// namespaces they belong to (`DiscoveryCatalog`, discovery.ts:35-38).
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DiscoveryCatalog {
    pub tools: Vec<DiscoveryTool>,
    pub namespaces: Vec<DiscoveryNamespace>,
}

/// The discovery globals [`discover`] answers, called with spread arguments
/// (`DISCOVERY_GLOBALS`, discovery.ts:41).
pub const DISCOVERY_GLOBALS: [&str; 4] =
    ["api", "searchTools", "describeTool", "describeNamespace"];

/// Results of `searchTools()` unless it says `limit` (discovery.ts:47).
const DEFAULT_SEARCH_LIMIT: usize = 8;

/// The code mode tool's description, the same for every conversation: the
/// script environment and `api()`. Hosts append their extras (the `models`
/// API, a docs path) and list the tools in the `codemode` prompt section
/// ([`codemode_section`]) (`CODEMODE_DESCRIPTION`, discovery.ts:66-71).
pub const CODEMODE_DESCRIPTION: &str = "Run JavaScript in a sandbox: the input is the raw body of an async function (not JSON, no code fence). Tools are `await tools.<name>(args)`: the tools you are offered, and the tools and namespaces in the `codemode` section. Calls resolve to JSON values, or text for tools without an output type, and reject on failure, unless a tool with an output type resolves with a value reporting it (check its fields). Only what you `return` or `text()` comes back, so filter, join and count inside the script.\nBefore first use, `return await api(...)` shows APIs: a namespace (signatures, or its tool names when it is large), tools by name (with their whole documentation), or `{ query: \"what you want to do\", namespace? }` to search. Ask for everything you need in one call; \"…\" marks text cut short.\nAlso: `console.log()`, `image(dataUrlOrImageBlock)`, `exit()`, `store(key, value)`/`load(key)` across calls, an optional first line `// @options: {\"max_output_tokens\": 10000, \"timeout_ms\": 60000}`.";

/// How a pending namespace without listed tools is marked where it is listed:
/// what a script can do about it (discovery.ts:74).
const PENDING_NOTE: &str =
    "connecting: its tools are not listed yet; a call to one by name waits for it";

/// Characters per token when estimating the cost of a declaration in the
/// `codemode` section (discovery.ts:77).
const CHARS_PER_TOKEN: usize = 4;

/// Characters of the namespace lines together (discovery.ts:83).
const NAMESPACE_LINES_CHARS: usize = 4096;

/// Answer a call of discovery global `global` with the script's arguments
/// `args`. `Err` for invalid arguments (`discover`, discovery.ts:51-61).
pub fn discover(catalog: &DiscoveryCatalog, global: &str, args: &[Value]) -> Result<Value, String> {
    match global {
        "api" => {
            let mut flat: Vec<Value> = Vec::new();
            for arg in args {
                match arg {
                    Value::Array(items) => flat.extend(items.iter().cloned()),
                    other => flat.push(other.clone()),
                }
            }
            Ok(Value::String(answer_api(catalog, &flat)))
        }
        "searchTools" => search_tools(catalog, args),
        "describeTool" => describe_tool(catalog, args.first()),
        "describeNamespace" => describe_namespace(catalog, args.first()),
        other => Err(format!("Unknown discovery global \"{other}\"")),
    }
}

fn is_connecting(namespace: &DiscoveryNamespace, tools: &[&DiscoveryTool]) -> bool {
    namespace.pending && tools.is_empty()
}

fn tools_of<'a>(catalog: &'a DiscoveryCatalog, namespace: &str) -> Vec<&'a DiscoveryTool> {
    catalog
        .tools
        .iter()
        .filter(|tool| tool.namespace.as_deref() == Some(namespace))
        .collect()
}

/// The `codemode` prompt section: the names of the catalog's tools without a
/// namespace, then the catalog's namespaces by name, one line each with its
/// description. Declarations follow (tools without a namespace first, then
/// each namespace's under its line) as far as `budget` (estimated tokens)
/// allows, and always for the tools in `inline`; a tool shown with its
/// declaration is not named. Hosts pick the tools and namespaces; `None` when
/// there are none (`codemodeSection`, discovery.ts:94-143).
pub fn codemode_section(
    catalog: &DiscoveryCatalog,
    budget: i64,
    inline: &HashSet<String>,
) -> Option<String> {
    if catalog.tools.is_empty() && catalog.namespaces.is_empty() {
        return None;
    }
    let mut namespaces: Vec<&DiscoveryNamespace> = catalog.namespaces.iter().collect();
    // JS `localeCompare` orders case-insensitively for ASCII names; sort by the
    // lowercase code points first (ties keep code-point order).
    namespaces.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    let mut groups: Vec<Vec<SectionEntry>> = namespaces.iter().map(|_| Vec::new()).collect();
    let mut ungrouped: Vec<SectionEntry> = Vec::new();
    for tool in &catalog.tools {
        let id = to_codemode_identifier(&tool.name);
        let heading = if id == tool.name {
            format!("### `{id}`")
        } else {
            format!("### `{id}` (`{}`)", tool.name)
        };
        let text = format!("{heading}\n{}", render_tool_sample(&tool.info()).trim());
        let cost = text.encode_utf16().count().div_ceil(CHARS_PER_TOKEN) as i64;
        let entry = SectionEntry {
            name: tool.name.clone(),
            text,
            cost,
        };
        match tool
            .namespace
            .as_deref()
            .and_then(|namespace| namespaces.iter().position(|ns| ns.name == namespace))
        {
            Some(index) => groups[index].push(entry),
            None => ungrouped.push(entry),
        }
    }
    let mut budgeted: Vec<Vec<SectionEntry>> = Vec::with_capacity(groups.len() + 1);
    budgeted.push(
        ungrouped
            .iter()
            .filter(|entry| !inline.contains(&entry.name))
            .map(Clone::clone)
            .collect(),
    );
    for group in &groups {
        budgeted.push(
            group
                .iter()
                .filter(|entry| !inline.contains(&entry.name))
                .map(Clone::clone)
                .collect(),
        );
    }
    let mut shown = select_declarations(&budgeted, budget);
    shown.extend(inline.iter().cloned());

    let declarations = |entries: &[SectionEntry]| -> Vec<String> {
        entries
            .iter()
            .filter(|entry| shown.contains(&entry.name))
            .map(|entry| format!("\n{}\n", entry.text))
            .collect()
    };
    let mut lines = declarations(&ungrouped);
    let unlisted: Vec<&SectionEntry> = ungrouped
        .iter()
        .filter(|entry| !shown.contains(&entry.name))
        .collect();
    if !unlisted.is_empty() {
        lines.push(format!(
            "Tools scripts can call: {}",
            unlisted
                .iter()
                .map(|entry| to_codemode_identifier(&entry.name))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !namespaces.is_empty() {
        lines.push(
            "Namespaces of tools scripts can call; a namespace is not a tool, api(\"<namespace>\") shows its tools:"
                .to_owned(),
        );
    }
    let heads: Vec<String> = namespaces
        .iter()
        .enumerate()
        .map(|(index, namespace)| {
            if namespace.pending && groups[index].is_empty() {
                format!("{} ({PENDING_NOTE})", namespace.name)
            } else {
                namespace.name.clone()
            }
        })
        .collect();
    let names: i64 = heads
        .iter()
        .map(|head| head.encode_utf16().count() as i64 + 3)
        .sum();
    let per_line = (NAMESPACE_LINES_CHARS as i64 - names) / (namespaces.len().max(1) as i64) - 2;
    for (index, namespace) in namespaces.iter().enumerate() {
        let whole = namespace
            .description
            .as_deref()
            .map(collapse_whitespace)
            .unwrap_or_default();
        let summary = if whole.encode_utf16().count() as i64 <= per_line {
            whole
        } else if per_line > 1 {
            let sliced = slice_utf16(&whole, (per_line - 1) as usize);
            format!("{}…", sliced.trim_end())
        } else {
            String::new()
        };
        if summary.is_empty() {
            lines.push(format!("- {}", heads[index]));
        } else {
            lines.push(format!("- {}: {summary}", heads[index]));
        }
        lines.extend(declarations(&groups[index]));
    }
    Some(lines.join("\n"))
}

#[derive(Debug, Clone)]
struct SectionEntry {
    name: String,
    text: String,
    cost: i64,
}

/// The declarations that fit the budget: in each round every group (tools
/// without a namespace first, then namespaces by name) places its cheapest
/// remaining tool; a group whose next tool does not fit drops out while the
/// others continue (`selectDeclarations`, discovery.ts:208-224).
fn select_declarations(groups: &[Vec<SectionEntry>], budget: i64) -> HashSet<String> {
    let mut queues: Vec<Vec<SectionEntry>> = groups
        .iter()
        .map(|entries| {
            let mut entries = entries.clone();
            entries.sort_by_key(|entry| entry.cost);
            entries
        })
        .collect();
    let mut shown: HashSet<String> = HashSet::new();
    let mut remaining = budget;
    let mut active: Vec<usize> = (0..queues.len())
        .filter(|index| !queues[*index].is_empty())
        .collect();
    while !active.is_empty() {
        let mut next_active: Vec<usize> = Vec::new();
        for index in active {
            let Some(next) = queues[index].first() else {
                continue;
            };
            if next.cost > remaining {
                continue;
            }
            remaining -= next.cost;
            let entry = queues[index].remove(0);
            shown.insert(entry.name);
            if !queues[index].is_empty() {
                next_active.push(index);
            }
        }
        active = next_active;
    }
    shown
}

/// The namespaces a discovery call names, for a host to wait for those still
/// pending before it answers (`namedNamespaces`, discovery.ts:152-182).
pub fn named_namespaces<'a>(
    catalog: &'a DiscoveryCatalog,
    global: &str,
    args: &[Value],
) -> Vec<&'a DiscoveryNamespace> {
    let mut named: Vec<&'a DiscoveryNamespace> = Vec::new();
    let mut by_name = |name: Option<&Value>| {
        let Some(Value::String(name)) = name else {
            return;
        };
        let wanted = loose_name(name);
        for namespace in &catalog.namespaces {
            let matched = namespace.alias_names().any(|alias| {
                let alias = loose_name(alias);
                wanted == alias || wanted.starts_with(&format!("{alias}__"))
            });
            if matched && !named.iter().any(|existing| existing.name == namespace.name) {
                named.push(namespace);
            }
        }
    };
    let first = args.first();
    let second = args.get(1).and_then(Value::as_object);
    match global {
        "api" => {
            let mut flat: Vec<&Value> = Vec::new();
            for arg in args {
                match arg {
                    Value::Array(items) => flat.extend(items.iter()),
                    other => flat.push(other),
                }
            }
            for arg in flat {
                if let Some(object) = arg.as_object() {
                    by_name(object.get("namespace"));
                } else {
                    by_name(Some(arg));
                }
            }
        }
        "searchTools" => {
            if let Some(second) = second {
                by_name(second.get("namespace"));
            }
        }
        "describeTool" | "describeNamespace" => by_name(first),
        _ => {}
    }
    named
}

/// What the tools the model is offered resolve to in scripts, in one line, for
/// hosts whose tool declarations do not say it
/// (`offeredToolsLine`, discovery.ts:189-205).
pub fn offered_tools_line(tools: &[DiscoveryTool]) -> Option<String> {
    let mut calls_by_shape: Vec<(String, Vec<String>)> = Vec::new();
    for tool in tools {
        let Some(shape) = describe_tool_output(&tool.name, tool.output_schema.as_ref()) else {
            continue;
        };
        let call = format!("`tools.{}()`", to_codemode_identifier(&tool.name));
        match calls_by_shape
            .iter_mut()
            .find(|(existing, _)| *existing == shape)
        {
            Some((_, calls)) => calls.push(call),
            None => calls_by_shape.push((shape, vec![call])),
        }
    }
    if calls_by_shape.is_empty() {
        return None;
    }
    let entries: Vec<String> = calls_by_shape
        .into_iter()
        .map(|(shape, calls)| format!("{} to {shape}", calls.join(", ")))
        .collect();
    Some(format!(
        "In scripts, the tools you are offered resolve to text, except: {}.",
        entries.join("; ")
    ))
}

/// `searchTools(query, { limit?, namespace? })`: the best matches, each with
/// its declaration (`searchTools`, discovery.ts:231-250).
fn search_tools(catalog: &DiscoveryCatalog, args: &[Value]) -> Result<Value, String> {
    let query = match args.first() {
        Some(Value::String(query)) => query.clone(),
        _ => return Err("searchTools() expects a query string".to_owned()),
    };
    let options = args.get(1).and_then(Value::as_object);
    let limit = match options.and_then(|options| options.get("limit")) {
        None | Some(Value::Null) => DEFAULT_SEARCH_LIMIT,
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite() && number.fract() == 0.0 && *number > 0.0)
            .map(|number| number as usize)
            .ok_or_else(|| "searchTools() limit must be a positive integer".to_owned())?,
    };
    let namespace = match options.and_then(|options| options.get("namespace")) {
        None | Some(Value::Null) => None,
        Some(Value::String(namespace)) => Some(namespace.clone()),
        Some(_) => return Err("searchTools() namespace must be a string".to_owned()),
    };
    let within = match namespace {
        Some(namespace) if !namespace.is_empty() => Some(find_namespaces(catalog, &namespace)),
        _ => None,
    };
    let matches = search_catalog(catalog, &query, limit, within.as_deref());
    Ok(Value::Array(
        matches
            .into_iter()
            .map(|tool| {
                json!({
                    "name": to_codemode_identifier(&tool.name),
                    "description": render_tool_sample(&tool.info()),
                })
            })
            .collect(),
    ))
}

/// `describeTool(name)`: the tool's declaration, or undefined
/// (`describeTool`, discovery.ts:251-258).
fn describe_tool(catalog: &DiscoveryCatalog, name: Option<&Value>) -> Result<Value, String> {
    let Some(Value::String(name)) = name else {
        return Err("describeTool() expects a tool name".to_owned());
    };
    let tool = catalog.tools.iter().find(|candidate| {
        candidate.name == *name || to_codemode_identifier(&candidate.name) == *name
    });
    Ok(tool
        .map(|tool| Value::String(render_tool_sample(&tool.info())))
        .unwrap_or(Value::Null))
}

/// `describeNamespace(name)`: the namespace with its instructions and the
/// identifiers of its tools, or undefined (`describeNamespace`, discovery.ts:260-278).
fn describe_namespace(catalog: &DiscoveryCatalog, name: Option<&Value>) -> Result<Value, String> {
    let Some(Value::String(name)) = name else {
        return Err("describeNamespace() expects a namespace name".to_owned());
    };
    let id = to_codemode_identifier(name);
    let namespace = catalog.namespaces.iter().find(|candidate| {
        candidate
            .alias_names()
            .any(|alias| alias == name || to_codemode_identifier(alias) == id)
    });
    let Some(namespace) = namespace else {
        return Ok(Value::Null);
    };
    let mut object = Map::new();
    object.insert("name".to_owned(), Value::String(namespace.name.clone()));
    if let Some(description) = namespace
        .description
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        object.insert(
            "description".to_owned(),
            Value::String(description.to_owned()),
        );
    }
    if let Some(instructions) = namespace
        .instructions
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        object.insert(
            "instructions".to_owned(),
            Value::String(instructions.to_owned()),
        );
    }
    object.insert(
        "tools".to_owned(),
        Value::Array(
            tools_of(catalog, &namespace.name)
                .into_iter()
                .map(|tool| Value::String(to_codemode_identifier(&tool.name)))
                .collect(),
        ),
    );
    Ok(Value::Object(object))
}

/// The `limit` best matches for `query` among the catalog's tools, best first
/// (BM25 over names, descriptions, parameters and namespace text), among the
/// tools of `within` when given. Within one namespace its text is left out:
/// every candidate shares it, so its words would match every tool instead of
/// telling them apart (`searchCatalog`, discovery.ts:283-308).
pub fn search_catalog<'a>(
    catalog: &'a DiscoveryCatalog,
    query: &str,
    limit: usize,
    within: Option<&[DiscoveryNamespace]>,
) -> Vec<&'a DiscoveryTool> {
    let namespaces: HashMap<&str, &DiscoveryNamespace> = catalog
        .namespaces
        .iter()
        .map(|namespace| (namespace.name.as_str(), namespace))
        .collect();
    let pool: Vec<&DiscoveryTool> = match within {
        None => catalog.tools.iter().collect(),
        Some(within) => catalog
            .tools
            .iter()
            .filter(|tool| {
                within
                    .iter()
                    .any(|namespace| Some(namespace.name.as_str()) == tool.namespace.as_deref())
            })
            .collect(),
    };
    let documents: Vec<SearchDocument> = pool
        .iter()
        .map(|tool| {
            let namespace = if within.is_none() {
                tool.namespace
                    .as_deref()
                    .and_then(|name| namespaces.get(name).copied())
            } else {
                None
            };
            SearchDocument {
                name: tool.name.clone(),
                text: tool_search_text(tool.description.as_deref(), tool.input_schema.as_ref()),
                namespace_text: namespace.map(|namespace| {
                    [
                        namespace.name.clone(),
                        namespace.description.clone().unwrap_or_default(),
                        namespace.instructions.clone().unwrap_or_default(),
                    ]
                    .join(" ")
                }),
            }
        })
        .collect();
    rank_documents(query, &documents, limit)
        .into_iter()
        .filter_map(|name| pool.iter().copied().find(|tool| tool.name == name))
        .collect()
}

/// A name as models write it: lowercase, `.` and `/` as `__`, other characters
/// invalid in identifiers as `_`, without a leading `mcp__`
/// (`looseName`, discovery.ts:318-322).
fn loose_name(name: &str) -> String {
    let replaced = name.trim().replace(['.', '/'], "__");
    let identifier = to_codemode_identifier(&replaced).to_lowercase();
    identifier
        .strip_prefix("mcp__")
        .map(str::to_owned)
        .unwrap_or(identifier)
}

/// The namespaces `name` names, in any spelling (see [`loose_name`]), by their
/// name or an alias (`findNamespaces`, discovery.ts:325-330).
fn find_namespaces(catalog: &DiscoveryCatalog, name: &str) -> Vec<DiscoveryNamespace> {
    let wanted = loose_name(name);
    catalog
        .namespaces
        .iter()
        .filter(|namespace| {
            namespace
                .alias_names()
                .any(|alias| loose_name(alias) == wanted)
        })
        .cloned()
        .collect()
}

/// Tools a bare name may mean (`get_me` for `mcp__github__get_me`) are listed
/// up to this many (discovery.ts:333).
const MAX_NAME_MATCHES: usize = 5;

/// The tools `name` names (`findTools`, discovery.ts:341-350).
fn find_tools<'a>(catalog: &'a DiscoveryCatalog, name: &str) -> Vec<&'a DiscoveryTool> {
    let wanted = loose_name(name);
    let named: Vec<&DiscoveryTool> = catalog
        .tools
        .iter()
        .filter(|tool| loose_name(&tool.name) == wanted)
        .collect();
    if !named.is_empty() {
        return named;
    }
    let prefixed: Vec<&DiscoveryTool> = catalog
        .tools
        .iter()
        .filter(|tool| {
            tool.namespace.as_deref().is_some_and(|namespace| {
                wanted == format!("{}__{}", loose_name(namespace), loose_name(&tool.name))
            })
        })
        .collect();
    if !prefixed.is_empty() {
        return prefixed;
    }
    catalog
        .tools
        .iter()
        .filter(|tool| loose_name(&tool.name).ends_with(&format!("__{wanted}")))
        .take(MAX_NAME_MATCHES)
        .collect()
}

/// Results of an `api()` search unless it says `limit` (discovery.ts:353).
const API_SEARCH_LIMIT: usize = 6;
/// Search results after this many are one line each (discovery.ts:355).
const FULL_SEARCH_HITS: usize = 2;
/// A namespace whose signatures are longer than this many characters is shown
/// as an index of its tool names (discovery.ts:357).
const NAMESPACE_BUDGET: usize = 6000;
/// Namespace instructions longer than this are not shown in answers
/// (discovery.ts:359).
const INSTRUCTIONS_CHARS: usize = 400;

/// `api(...args)`: each argument is a namespace (its signatures, or an index of
/// its tools when large), a tool by name (its whole documentation),
/// `{ query, namespace?, limit? }` (a search), `{ namespace }` (the namespace),
/// or a string that names nothing (a search for it) (`answerApi`, discovery.ts:366-392).
fn answer_api(catalog: &DiscoveryCatalog, args: &[Value]) -> String {
    let mut answer = Answer::new(catalog);
    for arg in args {
        if let Some(object) = arg.as_object() {
            let query = object
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let namespace = object.get("namespace").and_then(Value::as_str);
            let limit = match object.get("limit").and_then(Value::as_f64) {
                Some(limit) if limit > 0.0 => limit.ceil() as usize,
                _ => API_SEARCH_LIMIT,
            };
            if !query.is_empty() {
                answer.search(query, namespace, limit);
            } else if let Some(namespace) = namespace {
                answer.namespace(namespace);
            } else {
                answer.line(
                    "// api() takes tool and namespace names, { query, namespace?, limit? } and { namespace }",
                );
            }
            continue;
        }
        let name = js_string(arg);
        let namespaces = find_namespaces(catalog, &name);
        if !namespaces.is_empty() {
            for namespace in &namespaces {
                answer.namespace_view(namespace);
            }
            continue;
        }
        let tools = find_tools(catalog, &name);
        if !tools.is_empty() {
            answer.tools(&tools);
        } else {
            answer.line(&format!(
                "// no namespace or tool named \"{name}\"; searching instead"
            ));
            answer.search(&name, None, API_SEARCH_LIMIT);
        }
    }
    answer.text()
}

/// How much of a tool a signature shows (discovery.ts:407).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Detail {
    Summary,
    Hit,
    Full,
}

/// A search hit's description up to this many characters is shown whole
/// (discovery.ts:410).
const HIT_DESCRIPTION_CHARS: usize = 600;

/// One `api()` answer: its blocks, the namespace headers already shown, and the
/// named types it declares (`Answer`, discovery.ts:413-531).
struct Answer<'a> {
    catalog: &'a DiscoveryCatalog,
    blocks: Vec<String>,
    headers: HashSet<String>,
    types: TypeWriter,
}

impl<'a> Answer<'a> {
    fn new(catalog: &'a DiscoveryCatalog) -> Self {
        Answer {
            catalog,
            blocks: Vec::new(),
            headers: HashSet::new(),
            types: TypeWriter::new(),
        }
    }

    fn line(&mut self, text: &str) {
        self.blocks.push(text.to_owned());
    }

    fn namespace(&mut self, name: &str) {
        let namespaces = find_namespaces(self.catalog, name);
        if namespaces.is_empty() {
            self.line(&format!("// no namespace named \"{name}\""));
        }
        for namespace in &namespaces {
            self.namespace_view(namespace);
        }
    }

    /// A namespace: whole documentation when it fits the budget, else its
    /// signatures, else an index of its tools (`namespaceView`, discovery.ts:433-455).
    fn namespace_view(&mut self, namespace: &DiscoveryNamespace) {
        if self.fitting(namespace, Detail::Full) || self.fitting(namespace, Detail::Summary) {
            return;
        }
        let tools = tools_of(self.catalog, &namespace.name);
        let header = self.header(Some(&namespace.name));
        let prefix = format!("{}__", namespace.name);
        let names: Vec<String> = tools
            .iter()
            .map(|tool| {
                tool.name
                    .strip_prefix(&prefix)
                    .unwrap_or(&tool.name)
                    .to_owned()
            })
            .collect();
        let called = if tools.iter().all(|tool| tool.name.starts_with(&prefix)) {
            format!(
                ", called as tools.{}<name>(args)",
                to_codemode_identifier(&prefix)
            )
        } else {
            String::new()
        };
        let examples = names
            .iter()
            .take(2)
            .map(|name| serde_json::to_string(name).unwrap_or_else(|_| format!("\"{name}\"")))
            .collect::<Vec<_>>()
            .join(", ");
        let text = [
            header,
            format!(
                "// {} tools{called}. Signatures, several names at once: api({examples}); search: api({{ query: \"what you want to do\", namespace: \"{}\" }}).",
                tools.len(),
                namespace.name
            ),
            names.join(", "),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        self.blocks.push(text);
    }

    /// Adds the namespace's tools at `detail` when they fit the budget;
    /// whether they did (`fitting`, discovery.ts:458-469).
    fn fitting(&mut self, namespace: &DiscoveryNamespace, detail: Detail) -> bool {
        let mut types = self.types.fork();
        let shown = self.headers.contains(&namespace.name);
        let tools: Vec<String> = tools_of(self.catalog, &namespace.name)
            .into_iter()
            .map(|tool| signature(tool, detail, &mut types))
            .collect();
        let header = self.header(Some(&namespace.name));
        let text = std::iter::once(header)
            .chain(tools)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if text.encode_utf16().count() > NAMESPACE_BUDGET {
            if !shown {
                self.headers.remove(&namespace.name);
            }
            return false;
        }
        self.types.adopt(types);
        self.blocks.push(text);
        true
    }

    /// Tools asked for by name, with their whole documentation, under their
    /// namespaces' headers (`tools`, discovery.ts:472-479).
    fn tools(&mut self, tools: &[&DiscoveryTool]) {
        let mut blocks: Vec<String> = Vec::new();
        for tool in tools {
            let header = self.header(tool.namespace.as_deref());
            let body = signature(tool, Detail::Full, &mut self.types);
            let block = [header, body]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            blocks.push(block);
        }
        self.blocks.push(blocks.join("\n"));
    }

    /// The best matches: the first few as signatures, the rest one line each
    /// (`search`, discovery.ts:486-517).
    fn search(&mut self, query: &str, namespace: Option<&str>, limit: usize) {
        let within = namespace.map(|namespace| find_namespaces(self.catalog, namespace));
        if let Some(within) = within.as_ref().filter(|within| !within.is_empty()) {
            let mut probe = Answer::new(self.catalog);
            if within
                .iter()
                .all(|candidate| probe.fitting(candidate, Detail::Full))
            {
                for candidate in within {
                    self.fitting(candidate, Detail::Full);
                }
                return;
            }
        }
        let where_ = namespace
            .map(|namespace| format!(" in {namespace}"))
            .unwrap_or_default();
        let empty_within = within.as_ref().is_some_and(Vec::is_empty);
        let found: Vec<&DiscoveryTool> = if empty_within || query.is_empty() {
            Vec::new()
        } else {
            search_catalog(self.catalog, query, limit, within.as_deref())
        };
        if found.is_empty() {
            if empty_within {
                self.line(&format!(
                    "// no namespace named \"{}\"",
                    namespace.unwrap_or_default()
                ));
            } else {
                self.line(&format!("// nothing matches \"{query}\"{where_}"));
            }
            if !empty_within {
                self.unsearched(within.as_deref());
            }
            return;
        }
        let mut lines: Vec<String> = vec![format!("// best matches for \"{query}\"{where_}")];
        for (index, tool) in found.iter().enumerate() {
            let header = if index < FULL_SEARCH_HITS {
                self.header(tool.namespace.as_deref())
            } else {
                String::new()
            };
            if !header.is_empty() {
                lines.push(header);
            }
            if index < FULL_SEARCH_HITS {
                lines.push(signature(tool, Detail::Hit, &mut self.types));
            } else {
                lines.push(brief(tool));
            }
        }
        if found.len() > FULL_SEARCH_HITS {
            lines.push("// full signatures: api(\"<name>\")".to_owned());
        }
        self.blocks.push(lines.join("\n"));
        self.unsearched(within.as_deref());
    }

    /// The connecting namespaces a search could not search, among `within` or
    /// all (`unsearched`, discovery.ts:520-528).
    fn unsearched(&mut self, within: Option<&[DiscoveryNamespace]>) {
        let connecting: Vec<&DiscoveryNamespace> = match within {
            Some(within) => within
                .iter()
                .filter(|namespace| {
                    is_connecting(namespace, &tools_of(self.catalog, &namespace.name))
                })
                .collect(),
            None => self
                .catalog
                .namespaces
                .iter()
                .filter(|namespace| {
                    is_connecting(namespace, &tools_of(self.catalog, &namespace.name))
                })
                .collect(),
        };
        if connecting.is_empty() {
            return;
        }
        let names = connecting
            .iter()
            .map(|namespace| namespace.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        self.line(&format!(
            "// not searched, still connecting: {names}; look again in a later script, or call a tool by name"
        ));
    }

    /// `// <namespace>` and its instructions, the first time the answer
    /// mentions the namespace; else empty (`header`, discovery.ts:534-545).
    fn header(&mut self, name: Option<&str>) -> String {
        let Some(name) = name else {
            return String::new();
        };
        if self.headers.contains(name) {
            return String::new();
        }
        self.headers.insert(name.to_owned());
        let namespace = self
            .catalog
            .namespaces
            .iter()
            .find(|candidate| candidate.name == name);
        let connecting = namespace.is_some_and(|namespace| {
            is_connecting(namespace, &tools_of(self.catalog, &namespace.name))
        });
        let title = if connecting {
            format!("// {name} ({PENDING_NOTE})")
        } else {
            format!("// {name}")
        };
        let text = namespace
            .and_then(|namespace| namespace.instructions.as_deref())
            .map(collapse_whitespace)
            .filter(|text| !text.is_empty());
        let Some(text) = text else {
            return title;
        };
        if text.encode_utf16().count() > INSTRUCTIONS_CHARS {
            return format!("{title} (instructions: describeNamespace(\"{name}\"))");
        }
        format!("{title}\n// {}", comment(&text))
    }

    fn text(self) -> String {
        let mut parts = self.types.declarations();
        parts.extend(self.blocks);
        parts.join("\n\n")
    }
}

/// A tool as `api()` shows it: its description as comments, then
/// `tools.<id>(args: T): Promise<R>;` (`signature`, discovery.ts:551-565).
fn signature(tool: &DiscoveryTool, detail: Detail, types: &mut TypeWriter) -> String {
    let description = tool.description.as_deref().unwrap_or("").trim().to_owned();
    let first = first_sentence(&description);
    let whole = detail == Detail::Full
        || (detail == Detail::Hit && description.encode_utf16().count() <= HIT_DESCRIPTION_CHARS);
    let lines: Vec<String> = if whole {
        description
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
            .collect()
    } else if first.encode_utf16().count() < description.encode_utf16().count() {
        vec![format!("{first} …")]
    } else {
        vec![first]
    };
    let type_detail = if detail == Detail::Full {
        Detail::Full
    } else {
        Detail::Summary
    };
    let input = match tool.input_schema.as_ref() {
        None => "unknown".to_owned(),
        Some(schema) => types.render(schema, type_detail, Role::Input),
    };
    let output = match tool.output_schema.as_ref() {
        None => "unknown".to_owned(),
        Some(schema) => types.render(schema, type_detail, Role::Output),
    };
    let mut rendered: Vec<String> = lines
        .into_iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| format!("// {}", comment(&line)))
        .collect();
    rendered.push(format!(
        "tools.{}(args: {input}): Promise<{output}>;",
        to_codemode_identifier(&tool.name)
    ));
    rendered.join("\n")
}

/// A search hit past the first few: `name(a, b?) — summary` (`brief`,
/// discovery.ts:559-565).
fn brief(tool: &DiscoveryTool) -> String {
    let empty = Map::new();
    let schema = tool
        .input_schema
        .as_ref()
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let required: HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|values| values.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let properties = schema.get("properties").and_then(Value::as_object);
    let params: Vec<String> = properties
        .map(|properties| {
            properties
                .keys()
                .map(|name| {
                    if required.contains(name.as_str()) {
                        name.clone()
                    } else {
                        format!("{name}?")
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    format!(
        "{}({}) — {}",
        to_codemode_identifier(&tool.name),
        params.join(", "),
        first_sentence(tool.description.as_deref().unwrap_or("").trim())
    )
}

/// The first sentence: up to the first period followed by whitespace, or the
/// first line. "e.g." does not end it (`firstSentence`, discovery.ts:569-571).
fn first_sentence(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    let mut output = String::new();
    for (index, character) in characters.iter().enumerate() {
        if *character == '\n' {
            break;
        }
        output.push(*character);
        if *character == '.' {
            let next = characters.get(index + 1).copied();
            if next.is_none() || next.is_some_and(char::is_whitespace) {
                break;
            }
        }
    }
    output.trim().to_owned()
}

/// Text that cannot end a comment it is put in (`comment`, discovery.ts:574-576).
fn comment(text: &str) -> String {
    text.replace("*/", "*\\/")
}

/// Characters of a parameter note in a summary (discovery.ts:579).
const NOTE_CHARS: usize = 120;
/// Levels of an output type a summary shows before `{…}` (discovery.ts:581).
const OUTLINE_DEPTH: usize = 2;
/// Local `$ref` expansions per rendered schema (discovery.ts:583).
const MAX_REF_EXPANSIONS: usize = 32;

/// Renders schemas as one-line TypeScript types for one answer (`TypeWriter`,
/// discovery.ts:600-727).
struct TypeWriter {
    named: Vec<(String, NamedType)>,
}

#[derive(Clone)]
struct NamedType {
    schema: Value,
    notes: Notes,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Notes {
    Whole,
    Short,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Input,
    Output,
}

impl TypeWriter {
    fn new() -> Self {
        TypeWriter { named: Vec::new() }
    }

    fn fork(&self) -> Self {
        TypeWriter {
            named: self.named.clone(),
        }
    }

    fn adopt(&mut self, other: TypeWriter) {
        self.named = other.named;
    }

    fn declarations(&self) -> Vec<String> {
        self.named
            .iter()
            .map(|(name, named)| format!("type {name} = {};", named.text))
            .collect()
    }

    /// Inputs show parameter notes; outputs show field notes only in full, and
    /// summaries outline them (`render`, discovery.ts:618-627).
    fn render(&mut self, schema: &Value, detail: Detail, role: Role) -> String {
        let notes = match role {
            Role::Input => {
                if detail == Detail::Full {
                    Notes::Whole
                } else {
                    Notes::Short
                }
            }
            Role::Output => {
                if detail == Detail::Full {
                    Notes::Whole
                } else {
                    Notes::None
                }
            }
        };
        let depth_limit = if role == Role::Output && detail == Detail::Summary {
            Some(OUTLINE_DEPTH)
        } else {
            None
        };
        let mut context = RenderContext {
            root: schema,
            resolving: Vec::new(),
            expansions: 0,
            notes,
            depth_limit,
        };
        self.type_of(schema, 0, &mut context)
    }

    fn type_of(&mut self, schema: &Value, depth: usize, context: &mut RenderContext) -> String {
        if schema.is_boolean() {
            return if schema.as_bool() == Some(true) {
                "unknown".to_owned()
            } else {
                "never".to_owned()
            };
        }
        let Some(object) = schema.as_object() else {
            return "unknown".to_owned();
        };
        if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
            return self.reference(reference, depth, context);
        }
        if let Some(value) = object.get("const") {
            return serde_json::to_string(value).unwrap_or_else(|_| "unknown".to_owned());
        }
        if let Some(values) = object.get("enum").and_then(Value::as_array) {
            return union(
                values
                    .iter()
                    .map(|value| {
                        serde_json::to_string(value).unwrap_or_else(|_| "unknown".to_owned())
                    })
                    .collect(),
            );
        }
        let variants = object
            .get("anyOf")
            .and_then(Value::as_array)
            .or_else(|| object.get("oneOf").and_then(Value::as_array));
        if let Some(variants) = variants {
            return union(
                variants
                    .iter()
                    .map(|variant| self.type_of(variant, depth, context))
                    .collect(),
            );
        }
        if let Some(parts) = object.get("allOf").and_then(Value::as_array) {
            let parts: Vec<String> = parts
                .iter()
                .map(|part| self.type_of(part, depth, context))
                .filter(|part| part != "unknown")
                .collect();
            if parts.is_empty() {
                return "unknown".to_owned();
            }
            return parts
                .iter()
                .map(|part| {
                    if part.contains(" | ") {
                        format!("({part})")
                    } else {
                        part.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(" & ");
        }
        let schema_type = object.get("type");
        if let Some(types) = schema_type.and_then(Value::as_array) {
            return union(
                types
                    .iter()
                    .map(|entry| {
                        let mut clone = object.clone();
                        clone.insert("type".to_owned(), entry.clone());
                        self.type_of(&Value::Object(clone), depth, context)
                    })
                    .collect(),
            );
        }
        match schema_type.and_then(Value::as_str) {
            Some("string") => "string".to_owned(),
            Some("number") | Some("integer") => "number".to_owned(),
            Some("boolean") => "boolean".to_owned(),
            Some("null") => "null".to_owned(),
            Some("array") => {
                let item = if object.get("items").is_some_and(Value::is_array) {
                    self.type_of(&Value::Null, depth, context)
                } else {
                    match object.get("items") {
                        Some(items) => self.type_of(items, depth, context),
                        None => self.type_of(&Value::Null, depth, context),
                    }
                };
                if is_compound(&item) {
                    format!("({item})[]")
                } else {
                    format!("{item}[]")
                }
            }
            Some("object") => self.object(object, depth, context),
            None => {
                if object.get("properties").is_some_and(Value::is_object)
                    || object.contains_key("additionalProperties")
                {
                    return self.object(object, depth, context);
                }
                if object.contains_key("items") {
                    let mut clone = object.clone();
                    clone.insert("type".to_owned(), Value::String("array".to_owned()));
                    return self.type_of(&Value::Object(clone), depth, context);
                }
                "unknown".to_owned()
            }
            Some(_) => "unknown".to_owned(),
        }
    }

    fn reference(&mut self, reference: &str, depth: usize, context: &mut RenderContext) -> String {
        if context.resolving.iter().any(|entry| entry == reference)
            || context.expansions >= MAX_REF_EXPANSIONS
        {
            return "unknown".to_owned();
        }
        let Some(target) = resolve_schema_ref(reference, context.root) else {
            return "unknown".to_owned();
        };
        context.expansions += 1;
        context.resolving.push(reference.to_owned());
        let rendered = self.type_of(&target, depth, context);
        context.resolving.pop();
        rendered
    }

    fn object(
        &mut self,
        schema: &Map<String, Value>,
        depth: usize,
        context: &mut RenderContext,
    ) -> String {
        let properties = schema
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if properties.is_empty() {
            if let Some(additional) = schema
                .get("additionalProperties")
                .filter(|value| value.is_object())
            {
                return format!(
                    "Record<string, {}>",
                    self.type_of(additional, depth + 1, context)
                );
            }
            let is_object_properties = schema.get("properties").is_some_and(Value::is_object);
            let additional_true = schema.get("additionalProperties") == Some(&Value::Bool(true));
            return if is_object_properties && !additional_true {
                "{}".to_owned()
            } else {
                "object".to_owned()
            };
        }
        if context.depth_limit.is_some_and(|limit| depth >= limit) {
            return "{…}".to_owned();
        }
        let title = if depth > 0
            && context.depth_limit.is_none()
            && schema
                .get("title")
                .and_then(Value::as_str)
                .is_some_and(is_identifier)
        {
            schema
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };
        let declared = title
            .as_deref()
            .and_then(|title| self.named.iter().find(|(name, _)| name == title));
        if let Some((_, declared)) = declared
            && declared.schema == Value::Object(schema.clone())
            && declared.notes == context.notes
        {
            return title.unwrap_or_default();
        }
        let declared_exists = declared.is_some();
        let required: HashSet<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|values| values.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut members: Vec<String> = Vec::new();
        for (name, property) in &properties {
            let key = if is_identifier(name) {
                name.clone()
            } else {
                serde_json::to_string(name).unwrap_or_else(|_| format!("\"{name}\""))
            };
            let optional = if required.contains(name.as_str()) {
                ""
            } else {
                "?"
            };
            let rendered = self.type_of(property, depth + 1, context);
            let note = note(property, context);
            members.push(format!("{key}{optional}: {rendered}{note}"));
        }
        let text = format!("{{ {} }}", members.join("; "));
        let Some(title) = title else {
            return text;
        };
        if declared_exists {
            return text;
        }
        self.named.push((
            title.clone(),
            NamedType {
                schema: Value::Object(schema.clone()),
                notes: context.notes,
                text: text.clone(),
            },
        ));
        title
    }
}

struct RenderContext<'a> {
    root: &'a Value,
    resolving: Vec<String>,
    expansions: usize,
    notes: Notes,
    depth_limit: Option<usize>,
}

/// A property's description as ` /* note */`, cut to [`NOTE_CHARS`] in
/// summaries (`note`, discovery.ts:725-732).
fn note(property: &Value, context: &RenderContext) -> String {
    if context.notes == Notes::None {
        return String::new();
    }
    let Some(description) = property
        .as_object()
        .and_then(|property| property.get("description"))
        .and_then(Value::as_str)
    else {
        return String::new();
    };
    let mut text = collapse_whitespace(description);
    if let Some(stripped) = text.strip_suffix('.') {
        text = stripped.to_owned();
    }
    if text.is_empty() {
        return String::new();
    }
    if context.notes == Notes::Short && text.encode_utf16().count() > NOTE_CHARS {
        text = format!("{}…", slice_utf16(&text, NOTE_CHARS - 1).trim_end());
    }
    format!(" /* {} */", comment(&text))
}

/// Whether a rendered type is a union or intersection at its top level,
/// outside brackets and string literals (`isCompound`, discovery.ts:734-746).
fn is_compound(rendered: &str) -> bool {
    let characters: Vec<char> = rendered.chars().collect();
    let mut depth = 0usize;
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if character == '"' {
            index += 1;
            while index < characters.len() && characters[index] != '"' {
                if characters[index] == '\\' {
                    index += 1;
                }
                index += 1;
            }
        } else if "{([<".contains(character) {
            depth += 1;
        } else if "})]>".contains(character) {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && (character == '|' || character == '&') {
            return true;
        }
        index += 1;
    }
    false
}

fn union(types: Vec<String>) -> String {
    let mut unique: Vec<String> = Vec::new();
    for item in types {
        if !unique.contains(&item) {
            unique.push(item);
        }
    }
    if unique.iter().any(|item| item == "unknown") {
        return "unknown".to_owned();
    }
    if unique.is_empty() {
        return "never".to_owned();
    }
    unique.join(" | ")
}

fn is_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' || first == '$' => {}
        _ => return false,
    }
    characters.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$')
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// JS `String.prototype.slice(0, end)` counted in UTF-16 code units.
fn slice_utf16(text: &str, end: usize) -> String {
    let mut units = 0usize;
    let mut output = String::new();
    for character in text.chars() {
        let width = character.len_utf16();
        if units + width > end {
            break;
        }
        units += width;
        output.push(character);
    }
    output
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Array(items) => items.iter().map(js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    //! Ports `packages/codemode/test/discovery.test.ts` @ Pi v1.10.0.

    use super::*;
    use serde_json::json;

    fn content_schema() -> Value {
        json!({
            "title": "McpContent",
            "type": "object",
            "properties": { "type": { "enum": ["text", "image"] }, "text": { "type": "string" } },
            "required": ["type"]
        })
    }

    fn result_schema(structured: Value) -> Value {
        json!({
            "type": "object",
            "properties": { "content": { "type": "array", "items": content_schema() }, "structuredContent": structured },
            "required": ["content"]
        })
    }

    fn catalog() -> DiscoveryCatalog {
        DiscoveryCatalog {
            namespaces: vec![
                DiscoveryNamespace {
                    name: "mcp__github".to_owned(),
                    description: Some("GitHub".to_owned()),
                    instructions: Some("Repositories are owner/name.".to_owned()),
                    ..Default::default()
                },
                DiscoveryNamespace {
                    name: "billing".to_owned(),
                    description: Some("Invoices".to_owned()),
                    aliases: vec!["money".to_owned()],
                    ..Default::default()
                },
            ],
            tools: vec![
                DiscoveryTool {
                    name: "mcp__github__get_release".to_owned(),
                    namespace: Some("mcp__github".to_owned()),
                    description: Some(
                        "Get the latest release of a repository. Drafts are left out.".to_owned(),
                    ),
                    input_schema: Some(json!({
                        "type": "object",
                        "properties": { "repo": { "type": "string", "description": "Repository, e.g. octo/cat." } },
                        "required": ["repo"]
                    })),
                    output_schema: Some(result_schema(json!({
                        "type": "object",
                        "properties": {
                            "tag": { "type": "string" },
                            "author": { "type": "object", "properties": { "login": { "type": "string" } } }
                        }
                    }))),
                },
                DiscoveryTool {
                    name: "mcp__github__list_issues".to_owned(),
                    namespace: Some("mcp__github".to_owned()),
                    description: Some("List issues of a repository.".to_owned()),
                    input_schema: Some(json!({
                        "type": "object",
                        "properties": { "repo": { "type": "string" }, "state": { "enum": ["open", "closed"] } }
                    })),
                    output_schema: Some(result_schema(json!({}))),
                },
                DiscoveryTool {
                    name: "list_invoices".to_owned(),
                    namespace: Some("billing".to_owned()),
                    description: Some(
                        "List invoices of an account.\nPages hold 10; pass next_cursor for the next page."
                            .to_owned(),
                    ),
                    input_schema: Some(json!({
                        "type": "object",
                        "properties": { "account": { "type": "string", "description": "Account slug" } },
                        "required": ["account"]
                    })),
                    output_schema: Some(json!({ "type": "object", "properties": { "amount": { "type": "integer", "description": "Cents" } } })),
                },
                DiscoveryTool {
                    name: "read".to_owned(),
                    namespace: None,
                    description: Some("Read a file.".to_owned()),
                    input_schema: Some(json!({ "type": "object", "properties": { "path": { "type": "string" } } })),
                    output_schema: None,
                },
            ],
        }
    }

    fn api(catalog: &DiscoveryCatalog, args: &[Value]) -> String {
        discover(catalog, "api", args)
            .expect("api")
            .as_str()
            .expect("string")
            .to_owned()
    }

    #[test]
    fn shows_a_small_namespace_whole_under_its_header_in_any_spelling() {
        let catalog = catalog();
        let text = api(&catalog, &[json!("GitHub")]);
        assert_eq!(text, api(&catalog, &[json!("mcp__github")]));
        assert!(
            text.contains("// mcp__github\n// Repositories are owner/name."),
            "{text}"
        );
        assert!(
            text.contains("// Get the latest release of a repository. Drafts are left out."),
            "{text}"
        );
        assert!(
            text.contains("tools.mcp__github__get_release(args: { repo: string /* Repository, e.g. octo/cat */ }): Promise<{ content: McpContent[]; structuredContent?: { tag?: string; author?: { login?: string } } }>;"),
            "{text}"
        );
        assert_eq!(text.matches("type McpContent = ").count(), 1, "{text}");
        assert!(api(&catalog, &[json!("money")]).contains("tools.list_invoices("));
    }

    #[test]
    fn shows_a_large_namespace_as_an_index_of_its_tool_names() {
        let many = DiscoveryCatalog {
            namespaces: vec![DiscoveryNamespace {
                name: "big".to_owned(),
                ..Default::default()
            }],
            tools: (0..300)
                .map(|index| DiscoveryTool {
                    name: format!("big__tool_{index}"),
                    namespace: Some("big".to_owned()),
                    description: Some(format!(
                        "Tool number {index} does a thing with a long description of what exactly it does."
                    )),
                    input_schema: Some(json!({ "type": "object", "properties": { "id": { "type": "string" } } })),
                    output_schema: None,
                })
                .collect(),
        };
        let text = discover(&many, "api", &[json!("big")]).expect("api");
        let text = text.as_str().expect("string");
        assert!(
            text.starts_with("// big\n// 300 tools, called as tools.big__<name>(args). Signatures, several names at once: api(\"tool_0\", \"tool_1\"); search: api({ query: \"what you want to do\", namespace: \"big\" }).\ntool_0, tool_1, "),
            "{text}"
        );
        assert_eq!(
            discover(&many, "api", &[json!({ "tool": "tool_7" })]).expect("api"),
            json!(
                "// api() takes tool and namespace names, { query, namespace?, limit? } and { namespace }"
            )
        );
        let text = discover(&many, "api", &[json!("tool_7")]).expect("api");
        assert!(
            text.as_str()
                .expect("string")
                .contains("tools.big__tool_7(")
        );
    }

    #[test]
    fn shows_tools_by_name_with_whole_description_and_field_notes() {
        let catalog = catalog();
        let text = api(&catalog, &[json!("billing.list_invoices")]);
        assert_eq!(text, api(&catalog, &[json!("list_invoices")]));
        assert!(
            text.contains("// List invoices of an account.\n// Pages hold 10; pass next_cursor for the next page."),
            "{text}"
        );
        assert!(
            text.contains("Promise<{ amount?: number /* Cents */ }>"),
            "{text}"
        );
    }

    #[test]
    fn never_shows_a_titled_type_with_less_detail_than_a_use_asks_for() {
        let note = format!("The item's name, {}end.", "long ".repeat(40));
        let item = json!({ "title": "Item", "type": "object", "properties": { "name": { "type": "string", "description": note } } });
        let shop = DiscoveryCatalog {
            namespaces: vec![],
            tools: vec![DiscoveryTool {
                name: "shop_create".to_owned(),
                description: Some("Create an item.".to_owned()),
                input_schema: Some(json!({ "type": "object", "properties": { "item": item } })),
                ..Default::default()
            }],
        };
        let text = api(
            &shop,
            &[json!({ "query": "create item" }), json!("shop_create")],
        );
        let trimmed = note.strip_suffix('.').unwrap_or(&note);
        assert!(text.contains(&format!("{trimmed} */")), "{text}");
    }

    #[test]
    fn finds_a_tool_by_name_within_its_namespace_and_every_tool_a_spelling_fits() {
        let tool = |name: &str| DiscoveryTool {
            name: name.to_owned(),
            namespace: Some("notes".to_owned()),
            description: Some(format!("{name}.")),
            ..Default::default()
        };
        let notes = DiscoveryCatalog {
            namespaces: vec![DiscoveryNamespace {
                name: "notes".to_owned(),
                ..Default::default()
            }],
            tools: vec![tool("notes__list"), tool("notes__read")],
        };
        for name in ["notes.list", "Notes/list", "notes__list", "list"] {
            assert_eq!(
                api(&notes, &[json!(name)]),
                "// notes\n// notes__list.\ntools.notes__list(args: unknown): Promise<unknown>;",
                "{name}"
            );
        }
        let mut with_list = notes.clone();
        with_list.tools.push(tool("list"));
        let text = api(&with_list, &[json!("notes.list")]);
        assert!(text.contains("tools.notes__list("), "{text}");
        assert!(!text.contains("tools.list("), "{text}");
        let mut shelves = notes.clone();
        shelves.namespaces.push(DiscoveryNamespace {
            name: "books".to_owned(),
            ..Default::default()
        });
        shelves.tools.push(DiscoveryTool {
            name: "books__list".to_owned(),
            namespace: Some("books".to_owned()),
            description: Some("books__list.".to_owned()),
            ..Default::default()
        });
        let both = api(&shelves, &[json!("list")]);
        assert!(both.contains("tools.notes__list("), "{both}");
        assert!(both.contains("tools.books__list("), "{both}");
        let single = DiscoveryCatalog {
            tools: vec![tool("notes_list")],
            ..notes.clone()
        };
        assert!(
            api(&single, &[json!("notes.list")])
                .contains("// no namespace or tool named \"notes.list\"")
        );
    }

    #[test]
    fn searches_showing_first_hits_as_signatures_and_the_rest_one_line_each() {
        let catalog = catalog();
        let text = api(
            &catalog,
            &[json!({ "query": "repository issues release invoices file" })],
        );
        assert!(
            text.contains("// best matches for \"repository issues release invoices file\""),
            "{text}"
        );
        assert!(
            text.contains("// full signatures: api(\"<name>\")"),
            "{text}"
        );
        assert!(
            api(&catalog, &[json!("latest release")])
                .contains("// no namespace or tool named \"latest release\"; searching instead")
        );
        assert_eq!(
            api(&catalog, &[json!({ "namespace": "billing" })]),
            api(&catalog, &[json!("billing")])
        );
        assert_eq!(
            api(
                &catalog,
                &[json!({ "query": "invoices", "namespace": "billing" })]
            ),
            api(&catalog, &[json!("billing")])
        );
        assert_eq!(
            api(&catalog, &[json!({ "query": "x", "namespace": "nope" })]),
            "// no namespace named \"nope\""
        );
    }

    #[test]
    fn shows_a_search_hits_short_description_whole() {
        let catalog = catalog();
        assert!(
            api(&catalog, &[json!({ "query": "invoices account", "limit": 1 })])
                .contains("// List invoices of an account.\n// Pages hold 10; pass next_cursor for the next page.")
        );
    }

    #[test]
    fn outlines_outputs_in_search_hits() {
        let catalog = catalog();
        let text = api(
            &catalog,
            &[json!({ "query": "latest release", "limit": 1 })],
        );
        assert!(
            text.contains("structuredContent?: { tag?: string; author?: {…} }"),
            "{text}"
        );
    }

    #[test]
    fn leaves_the_namespaces_own_text_out_when_searching_within_it() {
        let catalog = catalog();
        let found = discover(
            &catalog,
            "searchTools",
            &[json!("drafts"), json!({ "namespace": "github" })],
        )
        .expect("searchTools");
        let found: Vec<Value> = found.as_array().cloned().unwrap_or_default();
        let names: Vec<&str> = found
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(names, ["mcp__github__get_release"]);
        assert_eq!(
            discover(
                &catalog,
                "searchTools",
                &[json!("owner name"), json!({ "namespace": "github" })]
            )
            .expect("searchTools"),
            json!([])
        );
    }

    #[test]
    fn keeps_answering_search_tools_describe_tool_and_describe_namespace() {
        let catalog = catalog();
        let described = discover(&catalog, "describeTool", &[json!("read")]).expect("describeTool");
        assert!(
            described
                .as_str()
                .expect("string")
                .contains("codemode tool declaration:")
        );
        assert_eq!(
            discover(&catalog, "describeTool", &[json!("nope")]).expect("describeTool"),
            Value::Null
        );
        assert_eq!(
            discover(&catalog, "describeNamespace", &[json!("money")]).expect("describeNamespace"),
            json!({
                "name": "billing",
                "description": "Invoices",
                "tools": ["list_invoices"]
            })
        );
        assert_eq!(
            discover(&catalog, "searchTools", &[json!(1)]),
            Err("searchTools() expects a query string".to_owned())
        );
    }

    fn section_tool(name: &str, description: &str, namespace: Option<&str>) -> DiscoveryTool {
        DiscoveryTool {
            name: name.to_owned(),
            description: Some(description.to_owned()),
            input_schema: Some(json!({ "type": "object", "properties": {} })),
            output_schema: Some(json!({ "type": "string" })),
            namespace: namespace.map(str::to_owned),
        }
    }

    fn section_catalog() -> DiscoveryCatalog {
        let mut tools = vec![section_tool("read_notes", "Read notes.", None)];
        for suffix in ["a", "b", "c"] {
            tools.push(section_tool(
                &format!("mcp__github__{suffix}"),
                &format!("GitHub {suffix}."),
                Some("mcp__github"),
            ));
        }
        tools.push(section_tool(
            "mcp__docs__search",
            "Search docs.",
            Some("mcp__docs"),
        ));
        tools.push(section_tool(
            "mcp__docs__long",
            &"Long ".repeat(200),
            Some("mcp__docs"),
        ));
        DiscoveryCatalog {
            tools,
            namespaces: vec![
                DiscoveryNamespace {
                    name: "mcp__github".to_owned(),
                    description: Some("GitHub server".to_owned()),
                    instructions: Some("Long usage guide.".to_owned()),
                    ..Default::default()
                },
                DiscoveryNamespace {
                    name: "mcp__docs".to_owned(),
                    ..Default::default()
                },
            ],
        }
    }

    #[test]
    fn section_lists_tool_names_and_namespaces_with_zero_budget() {
        let catalog = section_catalog();
        assert_eq!(
            codemode_section(&catalog, 0, &HashSet::new()).as_deref(),
            Some(
                "Tools scripts can call: read_notes\nNamespaces of tools scripts can call; a namespace is not a tool, api(\"<namespace>\") shows its tools:\n- mcp__docs\n- mcp__github: GitHub server"
            )
        );
    }

    #[test]
    fn section_sorts_namespaces_case_insensitively() {
        let catalog = DiscoveryCatalog {
            tools: vec![],
            namespaces: vec![
                DiscoveryNamespace {
                    name: "mcp__Docs".to_owned(),
                    ..Default::default()
                },
                DiscoveryNamespace {
                    name: "alpha".to_owned(),
                    ..Default::default()
                },
            ],
        };
        let section = codemode_section(&catalog, 0, &HashSet::new()).expect("section");
        let lines: Vec<&str> = section.lines().collect();
        assert_eq!(lines[1], "- alpha");
        assert_eq!(lines[2], "- mcp__Docs");
    }

    #[test]
    fn section_fills_the_budget_round_robin_cheapest_first() {
        let catalog = section_catalog();
        let section = codemode_section(&catalog, 170, &HashSet::new()).expect("section");
        assert!(section.contains("### `read_notes`"), "{section}");
        assert!(!section.contains("Tools scripts can call:"), "{section}");
        assert!(
            section.contains("- mcp__docs\n\n### `mcp__docs__search`"),
            "{section}"
        );
        assert!(!section.contains("### `mcp__docs__long`"), "{section}");
        assert!(
            section.contains("- mcp__github: GitHub server\n\n### `mcp__github"),
            "{section}"
        );
        assert_eq!(
            codemode_section(&catalog, 170, &HashSet::new()),
            Some(section)
        );
    }

    #[test]
    fn section_shortens_namespace_descriptions_to_fit_keeping_every_name() {
        let many = DiscoveryCatalog {
            tools: vec![],
            namespaces: (0..100)
                .map(|index| DiscoveryNamespace {
                    name: format!("ns{index}"),
                    description: Some("x".repeat(400)),
                    ..Default::default()
                })
                .collect(),
        };
        let section = codemode_section(&many, 0, &HashSet::new()).expect("section");
        let lines: Vec<&str> = section.split('\n').skip(1).collect();
        assert_eq!(lines.len(), 100);
        assert!(lines.join("\n").encode_utf16().count() <= 4096);
        assert!(lines[99].starts_with("- ns99: ") && lines[99].ends_with('…'));
    }

    #[test]
    fn section_marks_a_pending_namespace_without_tools_as_connecting() {
        let note = "connecting: its tools are not listed yet; a call to one by name waits for it";
        let pending = DiscoveryCatalog {
            tools: vec![section_tool(
                "mcp__docs__search",
                "Search.",
                Some("mcp__docs"),
            )],
            namespaces: vec![
                DiscoveryNamespace {
                    name: "mcp__blender".to_owned(),
                    description: Some("Blender".to_owned()),
                    pending: true,
                    ..Default::default()
                },
                DiscoveryNamespace {
                    name: "mcp__docs".to_owned(),
                    pending: true,
                    ..Default::default()
                },
            ],
        };
        let section = codemode_section(&pending, 0, &HashSet::new()).expect("section");
        assert!(
            section.contains(&format!("- mcp__blender ({note}): Blender")),
            "{section}"
        );
        assert!(
            section.lines().any(|line| line == "- mcp__docs"),
            "{section}"
        );
        assert_eq!(
            discover(&pending, "api", &[json!("mcp__blender")]).expect("api"),
            json!(format!("// mcp__blender ({note})"))
        );
        let searched = discover(&pending, "api", &[json!({ "query": "search" })]).expect("api");
        assert!(
            searched.as_str().expect("string").contains(
                "// not searched, still connecting: mcp__blender; look again in a later script, or call a tool by name"
            )
        );
    }

    #[test]
    fn named_namespaces_reports_lookups_but_not_searches_across_namespaces() {
        let catalog = section_catalog();
        let named = |global: &str, args: &[Value]| -> Vec<String> {
            named_namespaces(&catalog, global, args)
                .into_iter()
                .map(|namespace| namespace.name.clone())
                .collect()
        };
        assert_eq!(
            named(
                "api",
                &[
                    json!("docs"),
                    json!("mcp__docs__search"),
                    json!({ "query": "q" })
                ]
            ),
            ["mcp__docs"]
        );
        assert_eq!(
            named("api", &[json!({ "query": "q", "namespace": "github" })]),
            ["mcp__github"]
        );
        assert_eq!(named("api", &[json!("Docs.Search")]), ["mcp__docs"]);
        assert!(named("api", &[json!("search the docs")]).is_empty());
        assert!(named("searchTools", &[json!("q")]).is_empty());
        assert_eq!(
            named("searchTools", &[json!("q"), json!({ "namespace": "docs" })]),
            ["mcp__docs"]
        );
        assert_eq!(
            named("describeTool", &[json!("mcp__docs__search")]),
            ["mcp__docs"]
        );
        assert_eq!(
            named("describeNamespace", &[json!("GitHub")]),
            ["mcp__github"]
        );
    }

    #[test]
    fn section_shows_inline_tools_whatever_the_budget_and_nothing_for_an_empty_catalog() {
        let catalog = section_catalog();
        let inline = HashSet::from(["mcp__docs__long".to_owned()]);
        let section = codemode_section(&catalog, 0, &inline).expect("section");
        assert!(
            section.contains("- mcp__docs\n\n### `mcp__docs__long`"),
            "{section}"
        );
        assert!(!section.contains("### `mcp__docs__search`"), "{section}");
        assert_eq!(
            codemode_section(&DiscoveryCatalog::default(), 1000, &HashSet::new()),
            None
        );
    }

    #[test]
    fn offered_tools_line_names_script_calls_and_shares_entries_of_the_same_shape() {
        let mcp_result = json!({
            "type": "object",
            "properties": { "content": { "type": "array" }, "structuredContent": {}, "isError": { "type": "boolean" } },
            "required": ["content"]
        });
        let line = offered_tools_line(&[
            DiscoveryTool {
                name: "read".to_owned(),
                output_schema: Some(json!({ "type": "string" })),
                ..Default::default()
            },
            DiscoveryTool {
                name: "bash".to_owned(),
                output_schema: Some(json!({
                    "type": "object",
                    "properties": { "output": { "type": "string" }, "exitCode": { "type": "number" } },
                    "required": ["output", "exitCode"]
                })),
                ..Default::default()
            },
            DiscoveryTool {
                name: "mcp__billing__list_invoices".to_owned(),
                output_schema: Some(mcp_result.clone()),
                ..Default::default()
            },
            DiscoveryTool {
                name: "mcp__dev-radius__search".to_owned(),
                output_schema: Some(mcp_result),
                ..Default::default()
            },
        ]);
        assert_eq!(
            line.as_deref(),
            Some(
                "In scripts, the tools you are offered resolve to text, except: `tools.bash()` to `{ output, exitCode }`; `tools.mcp__billing__list_invoices()`, `tools.mcp__dev_radius__search()` to `{ content, structuredContent?, isError? }`."
            )
        );
    }

    #[test]
    fn offered_tools_line_is_absent_when_every_tool_resolves_to_text() {
        assert_eq!(
            offered_tools_line(&[DiscoveryTool {
                name: "edit".to_owned(),
                output_schema: Some(json!({ "type": "string" })),
                ..Default::default()
            }]),
            None
        );
        assert_eq!(offered_tools_line(&[]), None);
    }
}
