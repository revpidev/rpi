//! The `codemode` tool definition and its `prepareLoadout` hook. Port of
//! `packages/coding-agent/src/extensions/codemode/tool.ts` @ b4afdddf.
//!
//! The tool is registered inactive (`exposure: model-only`,
//! `defaultActive: false`); enabling it is the `defaultTools`/`--tools`
//! governance surface owned by V16-13.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rpi_ext_host::api::ExtensionApi;
use rpi_ext_host::types::{
    ToolDefinition, ToolExecuteRequest, ToolExposure, ToolLoadout, ToolLoadoutChanges,
    ToolNamespace,
};
use serde_json::{Value, json};

use crate::extensions::codemode::description::{
    CodemodeDescriptionOptions, create_codemode_description, describe_script_call,
};
use crate::extensions::codemode::execute::{CodemodeToolOptions, execute_codemode};

pub const CODEMODE_TOOL_NAME: &str = "codemode";

/// Custom entry type holding one script's `store()` writes
/// (`CODEMODE_STORE_ENTRY_TYPE`).
pub const CODEMODE_STORE_ENTRY_TYPE: &str = "codemode-store";

/// Default for `inlineBudget`, in estimated tokens.
pub const DEFAULT_CODEMODE_INLINE_BUDGET: usize = 3000;

/// `codemode.mode` / `codemode.inlineBudget` types (settings-schema.ts:508 at Pi v1.10.0).
/// The key registration/validation lives in the settings manager (V16-13
/// FR-D R1/R2); these re-exports keep the codemode consumer surface stable.
pub use crate::core::settings_manager::{CodemodeMode, CodemodeSettings};

/// Reads the current settings (the app wires this to the session's settings
/// manager).
pub type CodemodeSettingsFn = Arc<dyn Fn() -> CodemodeSettings + Send + Sync>;

/// Reader for `codemode.mode` / `codemode.inlineBudget`
/// (`readMode`/`readInlineBudget`, codemode/index.ts:26-28 at Pi v1.10.0); the settings
/// manager applies the validation and the project-over-global merge
/// (V16-13 FR-D).
pub fn settings_from_manager(
    manager: &crate::core::settings_manager::SettingsManager,
) -> CodemodeSettings {
    manager.get_codemode_settings()
}

/// `ToolInfo` view of one registered tool (`agent-session.ts:1625-1638 at Pi v1.10.0`).
#[derive(Debug, Clone)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub output_schema: Option<Value>,
    pub exposure: ToolExposure,
    pub namespace: Option<ToolNamespace>,
    /// `promptGuidelines` (`getPromptGuidelines`, #10343): shown with the
    /// tool's declarations in the codemode description and by
    /// `describeTool()`, since the system prompt rules only cover declared
    /// tools.
    pub prompt_guidelines: Vec<String>,
}

/// Parse `pi.getAllTools()` JSON into [`ToolInfo`]s, skipping malformed
/// entries.
pub fn parse_tool_infos(api: &ExtensionApi) -> Vec<ToolInfo> {
    api.get_all_tools()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|tool| {
            let object = tool.as_object()?;
            let name = object.get("name")?.as_str()?.to_owned();
            Some(ToolInfo {
                name,
                description: object
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                parameters: object.get("parameters").cloned().unwrap_or(Value::Null),
                output_schema: object
                    .get("outputSchema")
                    .filter(|value| !value.is_null())
                    .cloned(),
                exposure: object
                    .get("exposure")
                    .and_then(|value| serde_json::from_value::<ToolExposure>(value.clone()).ok())
                    .unwrap_or_default(),
                namespace: object
                    .get("namespace")
                    .filter(|value| !value.is_null())
                    .and_then(|value| serde_json::from_value::<ToolNamespace>(value.clone()).ok()),
                prompt_guidelines: object
                    .get("promptGuidelines")
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// Convert a registered tool into the declaration-only view scripts see:
/// its description followed by its prompt guidelines, which the system
/// prompt only has for declared tools (`toCodemodeDeclaration`). Tools
/// without an output schema resolve to their text output.
pub fn to_codemode_declaration(
    tool: &ToolInfo,
    guidelines: &[String],
) -> rpi_codemode::CodemodeToolInfo {
    let bullets: Vec<String> = guidelines
        .iter()
        .map(|guideline| guideline.trim())
        .filter(|guideline| !guideline.is_empty())
        .map(|guideline| format!("- {guideline}"))
        .collect();
    let description = if bullets.is_empty() {
        tool.description.clone()
    } else {
        format!("{}\n\n{}", tool.description.trim(), bullets.join("\n"))
    };
    rpi_codemode::CodemodeToolInfo {
        name: tool.name.clone(),
        description: Some(description),
        input_schema: Some(tool.parameters.clone()),
        output_schema: Some(
            tool.output_schema
                .clone()
                .unwrap_or_else(|| json!({ "type": "string" })),
        ),
        signature: None,
    }
}

/// Tools a script may call: every given tool except the codemode tool
/// itself (tool.ts:162-164 at Pi v1.10.0).
pub fn get_codemode_callable_tools(tools: &[ToolInfo]) -> Vec<ToolInfo> {
    tools
        .iter()
        .filter(|tool| tool.name != CODEMODE_TOOL_NAME)
        .cloned()
        .collect()
}

/// The callable set of the current session (`ctx.tools` upstream): active
/// `direct` tools plus every `codemode`/`deferred` tool.
pub fn callable_tools(api: &ExtensionApi) -> Vec<ToolInfo> {
    let active: HashSet<String> = api
        .get_active_tools()
        .unwrap_or_default()
        .into_iter()
        .collect();
    get_codemode_callable_tools(&parse_tool_infos(api))
        .into_iter()
        .filter(|tool| match tool.exposure {
            ToolExposure::Codemode | ToolExposure::Deferred => true,
            ToolExposure::Direct => active.contains(&tool.name),
            _ => false,
        })
        .collect()
}

/// The loadout conversion of [`ToolInfo`] (the hook sees
/// [`rpi_ext_host::types::ToolLoadoutEntry`]).
fn loadout_tool_info(entry: &rpi_ext_host::types::ToolLoadoutEntry) -> ToolInfo {
    ToolInfo {
        name: entry.name.clone(),
        description: entry.description.clone(),
        parameters: entry.parameters.clone(),
        output_schema: entry.output_schema.clone(),
        exposure: ToolExposure::Direct,
        namespace: None,
        prompt_guidelines: Vec::new(),
    }
}

/// How the codemode tool presents tools that are both declared and callable
/// from scripts (`prepareCodemodeLoadout`, tool.ts:222-242 at Pi v1.10.0).
fn prepare_codemode_loadout(
    loadout: &ToolLoadout,
    options: &CodemodeToolOptions,
) -> ToolLoadoutChanges {
    let mode = (options.get_mode)();
    let is_direct = |name: &str| loadout.get_exposure(name) == ToolExposure::Direct;
    let callable: Vec<ToolInfo> = loadout
        .callable
        .iter()
        .map(loadout_tool_info)
        .filter(|tool| tool.name != CODEMODE_TOOL_NAME)
        .collect();
    let callable_names: HashSet<&str> = callable.iter().map(|tool| tool.name.as_str()).collect();
    let mut descriptions: HashMap<String, String> = HashMap::new();
    if mode == CodemodeMode::On {
        for tool in &loadout.declared {
            if callable_names.contains(tool.name.as_str()) {
                let info = loadout_tool_info(tool);
                descriptions.insert(tool.name.clone(), describe_script_call(&info));
            }
        }
    }
    let listed: Vec<ToolInfo> = if mode == CodemodeMode::Only {
        callable.clone()
    } else {
        callable
            .iter()
            .filter(|tool| !is_direct(&tool.name))
            .cloned()
            .collect()
    };
    let mut namespaces: HashMap<String, ToolNamespace> = HashMap::new();
    for tool in &listed {
        if let Some(namespace) = loadout.get_namespace(&tool.name) {
            namespaces.insert(tool.name.clone(), namespace.clone());
        }
    }
    let deferred: HashSet<String> = listed
        .iter()
        .filter(|tool| loadout.get_exposure(&tool.name) == ToolExposure::Deferred)
        .map(|tool| tool.name.clone())
        .collect();
    // Prompt guidelines of each listed tool (`getPromptGuidelines`, #10343):
    // the system prompt only has them for declared tools.
    let guidelines: HashMap<String, Vec<String>> = listed
        .iter()
        .map(|tool| {
            (
                tool.name.clone(),
                loadout.get_prompt_guidelines(&tool.name).to_vec(),
            )
        })
        .collect();
    descriptions.insert(
        CODEMODE_TOOL_NAME.to_owned(),
        create_codemode_description(
            &listed,
            &CodemodeDescriptionOptions {
                models: options.models,
                namespaces,
                deferred,
                guidelines,
                inline_budget: Some(
                    (options.get_inline_budget)()
                        .map(|budget| budget as usize)
                        .unwrap_or(DEFAULT_CODEMODE_INLINE_BUDGET),
                ),
            },
        ),
    );
    let declared_names: HashSet<&str> = loadout
        .declared
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    let hidden_declarations = if mode == CodemodeMode::Only {
        callable
            .iter()
            .filter(|tool| is_direct(&tool.name) && declared_names.contains(tool.name.as_str()))
            .map(|tool| tool.name.clone())
            .collect()
    } else {
        Vec::new()
    };
    ToolLoadoutChanges {
        descriptions: Some(descriptions),
        hidden_declarations: Some(hidden_declarations),
    }
}

/// `codemodeSchema` (tool.ts:96-100 at Pi v1.10.0).
pub fn codemode_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "code": { "type": "string", "description": "Raw JavaScript source." },
        },
        "required": ["code"],
        "additionalProperties": false,
    })
}

/// Whether `needle` appears as a whole JavaScript identifier (`\b` with the
/// ASCII `\w` class), so `ALL_TOOLSX` does not count as `ALL_TOOLS`.
fn contains_identifier_word(code: &str, needle: &str) -> bool {
    let is_word = |character: char| character.is_ascii_alphanumeric() || character == '_';
    let mut offset = 0;
    while let Some(index) = code[offset..].find(needle) {
        let start = offset + index;
        let before = code[..start].chars().next_back();
        let after = code[start + needle.len()..].chars().next();
        if !before.is_some_and(is_word) && !after.is_some_and(is_word) {
            return true;
        }
        offset = start + needle.len();
    }
    false
}

/// `createCodemodeToolDefinition` (tool.ts:244-267 at Pi v1.10.0).
/// `getScriptReach` (codemode/tool.ts:416-419 @ b4afdddf; removed in v1.10.0 —
/// reachesTools returns [] and V111-03 takes over): a script that
/// uses a discovery global reaches every tool; otherwise its identifier
/// words may name tools/namespaces (the MCP wait matches a namespace
/// contained in a word).
pub(crate) fn codemode_reaches_tools() -> rpi_ext_host::types::ReachesToolsFn {
    Arc::new(|input| {
        let code = input
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if [
            "searchTools",
            "describeNamespace",
            "describeTool",
            "ALL_TOOLS",
        ]
        .iter()
        .any(|needle| contains_identifier_word(code, needle))
        {
            return serde_json::Value::String("all".to_owned());
        }
        let mut words: Vec<String> = Vec::new();
        let mut current = String::new();
        for ch in code.chars() {
            // `code.match(/\w+/g)` upstream: ASCII word characters only.
            if ch.is_ascii_alphanumeric() || ch == '_' {
                current.push(ch);
            } else if !current.is_empty() {
                if !words.contains(&current) {
                    words.push(current.clone());
                }
                current.clear();
            }
        }
        if !current.is_empty() && !words.contains(&current) {
            words.push(current);
        }
        serde_json::Value::Array(words.into_iter().map(serde_json::Value::String).collect())
    })
}

pub fn create_codemode_tool_definition(
    api: ExtensionApi,
    model_runtime: Arc<crate::core::model_runtime::ModelRuntime>,
    settings: CodemodeSettingsFn,
) -> ToolDefinition {
    let options = CodemodeToolOptions {
        api,
        model_runtime,
        models: true,
        get_mode: Arc::new({
            let settings = settings.clone();
            move || settings().mode
        }),
        get_inline_budget: Arc::new(move || settings().inline_budget),
    };
    let prepare = options.clone();
    let execute = options.clone();
    ToolDefinition {
        name: CODEMODE_TOOL_NAME.to_owned(),
        label: CODEMODE_TOOL_NAME.to_owned(),
        // Replaced with the declarations of the callable tools when the tool
        // is activated.
        description: create_codemode_description(&[], &CodemodeDescriptionOptions {
            models: true,
            ..Default::default()
        }),
        prompt_snippet: Some("Run JavaScript that calls other tools".to_owned()),
        prompt_guidelines: Some(vec![
            "Use codemode to batch independent tool calls (Promise.allSettled), chain them, or filter large output, instead of many separate calls.".to_owned(),
        ]),
        parameters: codemode_schema(),
        // Capable models write the script as raw text instead of a JSON-escaped
        // string (tool.ts:261 at Pi v1.10.0).
        constrained_sampling: Some(codemode_constrained_sampling()),
        output_schema: None,
        // Scripts must not start other scripts (tool.ts:255 at Pi v1.10.0).
        exposure: ToolExposure::ModelOnly,
        namespace: None,
        annotations: None,
        default_active: Some(false),
        prepare_loadout: Some(Arc::new(move |loadout| {
            Ok(Some(prepare_codemode_loadout(loadout, &prepare)))
        })),
        reaches_tools: Some(codemode_reaches_tools()),
        render_shell: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(move |request: ToolExecuteRequest, ctx: rpi_ext_host::api::ExtensionContext| {
            let options = execute.clone();
            Box::pin(async move { execute_codemode(request, ctx, options).await })
        }),
        render_call: None,
        render_result: None,
    }
}

/// `constrainedSampling` (tool.ts:261 at Pi v1.10.0): the Lark grammar that fixes the
/// optional `// @options:` line; the OpenAI adapters consume the grammar
/// variants when the model supports grammar tools.
pub fn codemode_constrained_sampling() -> Value {
    json!({
        "type": "grammar",
        "variants": { "openai_lark": rpi_codemode::CODEMODE_SOURCE_GRAMMAR },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grammar_constrained_sampling_deserializes() {
        let parsed: rpi_ai::types::ConstrainedSampling =
            serde_json::from_value(codemode_constrained_sampling()).expect("grammar shape");
        match parsed {
            rpi_ai::types::ConstrainedSampling::Config(
                rpi_ai::types::ConstrainedSamplingConfig::Grammar { variants },
            ) => {
                assert_eq!(
                    variants.openai_lark.as_deref(),
                    Some(rpi_codemode::CODEMODE_SOURCE_GRAMMAR)
                );
            }
            other => panic!("expected grammar config, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod reachability_tests {
    use super::*;

    #[test]
    fn discovery_scripts_reach_every_tool_and_plain_scripts_return_words() {
        let reaches = codemode_reaches_tools();
        assert_eq!(
            reaches(&json!({"code": "return tools.searchTools('x')"})),
            json!("all")
        );
        assert_eq!(
            reaches(&json!({"code": "return tools.describeNamespace('docs')"})),
            json!("all")
        );
        assert_eq!(
            reaches(&json!({"code": "return ALL_TOOLS.length"})),
            json!("all")
        );
        // Only whole identifiers count, and `listTools` is not a discovery
        // global upstream.
        assert_ne!(
            reaches(&json!({"code": "const ALL_TOOLSX = 1; return listTools"})),
            json!("all")
        );
        // The fallback splitter is `\w+`: a hyphen and non-ASCII letters do
        // not join an identifier.
        let words = reaches(&json!({"code": "return tools.mcp__docs-server.get"}));
        let words = words.as_array().expect("word list");
        assert!(
            !words
                .iter()
                .any(|word| word.as_str() == Some("mcp__docs-server")),
            "{words:?}"
        );
        let words = reaches(&json!({"code": "const café = 1"}));
        assert!(
            !words
                .as_array()
                .expect("word list")
                .iter()
                .any(|word| word.as_str() == Some("café")),
            "{words}"
        );
        let words = reaches(&json!({"code": "await tools.mcp__docs__search({})"}));
        assert!(
            words
                .as_array()
                .unwrap()
                .iter()
                .any(|word| word.as_str() == Some("mcp__docs__search")),
            "{words}"
        );
    }
}
