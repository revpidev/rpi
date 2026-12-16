//! Model-facing codemode description and prompt section (port of the
//! description helpers in `packages/coding-agent/src/extensions/codemode/tool.ts`
//! and `packages/codemode/src/discovery.ts` @ Pi v1.10.0, 23b38e60). The
//! rendered text is a byte-parity surface.

use std::collections::HashSet;

use rpi_codemode::{
    CODEMODE_DESCRIPTION, DiscoveryCatalog, DiscoveryNamespace, DiscoveryTool, codemode_section,
    describe_tool_output, to_codemode_identifier,
};
use rpi_ext_host::types::{PendingNamespace, ToolExposure, ToolNamespace};

use crate::config::get_docs_path;
use crate::extensions::codemode::tool::{CodemodeMode, ToolInfo, to_codemode_declaration};

/// `CODEMODE_DOCS_PATH` (tool.ts:134 at Pi v1.10.0): the reference
/// model-facing doc.
pub fn codemode_docs_path() -> String {
    get_docs_path()
        .join("codemode.md")
        .to_string_lossy()
        .into_owned()
}

/// The fixed part of the codemode tool description; the details live in
/// [`codemode_docs_path`] (`describeScripts`, tool.ts:123-131 at Pi v1.10.0).
pub fn describe_scripts(models: bool) -> String {
    let reference = format!(
        "When a script does not work as described: {}.",
        codemode_docs_path()
    );
    if models {
        format!(
            "{CODEMODE_DESCRIPTION}\n`models`: classifiers and image generation, described in the same file. {reference}"
        )
    } else {
        format!("{CODEMODE_DESCRIPTION}\n{reference}")
    }
}

/// Convert a [`ToolNamespace`] into the discovery catalog's namespace shape.
pub(crate) fn discovery_namespace(namespace: &ToolNamespace, pending: bool) -> DiscoveryNamespace {
    DiscoveryNamespace {
        name: namespace.name.clone(),
        description: namespace.description.clone(),
        instructions: namespace.instructions.clone(),
        aliases: namespace.aliases.clone().unwrap_or_default(),
        pending,
    }
}

/// The `codemode` prompt section: the namespaces of the tools scripts can
/// call, one line each, and the names of the other tools, with declarations
/// within `budget` (estimated tokens). It lists the tools without `direct`
/// exposure; with mode `only` also the active `direct` tools, with their
/// declarations whatever the budget, since requests leave those out
/// (`createCodemodeSection`, tool.ts:175-199 at Pi v1.10.0).
pub fn create_codemode_section(
    tools: &[ToolInfo],
    pending: &[PendingNamespace],
    active: &HashSet<String>,
    mode: CodemodeMode,
    budget: usize,
) -> Option<String> {
    let hidden = |tool: &ToolInfo| {
        mode == CodemodeMode::Only
            && tool.exposure == ToolExposure::Direct
            && active.contains(&tool.name)
    };
    let listed: Vec<&ToolInfo> = tools
        .iter()
        .filter(|tool| {
            matches!(
                tool.exposure,
                ToolExposure::Codemode | ToolExposure::Deferred
            ) || hidden(tool)
        })
        .collect();
    let mut namespaces: Vec<DiscoveryNamespace> = Vec::new();
    for tool in &listed {
        if let Some(namespace) = &tool.namespace
            && !namespaces
                .iter()
                .any(|existing| existing.name == namespace.name)
        {
            namespaces.push(discovery_namespace(namespace, false));
        }
    }
    for entry in pending {
        let namespace = &entry.namespace;
        if let Some(existing) = namespaces
            .iter_mut()
            .find(|existing| existing.name == namespace.name)
        {
            existing.pending = true;
        } else {
            namespaces.push(discovery_namespace(namespace, true));
        }
    }
    let catalog = DiscoveryCatalog {
        tools: listed
            .iter()
            .filter(|tool| tool.exposure != ToolExposure::Deferred)
            .map(|tool| {
                let declaration = to_codemode_declaration(tool, &tool.prompt_guidelines);
                DiscoveryTool {
                    name: declaration.name,
                    description: declaration.description,
                    input_schema: declaration.input_schema,
                    output_schema: declaration.output_schema,
                    namespace: tool
                        .namespace
                        .as_ref()
                        .map(|namespace| namespace.name.clone()),
                }
            })
            .collect(),
        namespaces,
    };
    let inline: HashSet<String> = listed
        .iter()
        .filter(|tool| hidden(tool))
        .map(|tool| tool.name.clone())
        .collect();
    codemode_section(&catalog, budget as i64, &inline)
}

/// A declared tool's description followed by how scripts call it and what the
/// call resolves to, or `None` for a tool that resolves to its text, which the
/// codemode tool's description says is the default (`describeScriptCall`,
/// tool.ts:210-214 at Pi v1.10.0).
pub fn describe_script_call(tool: &ToolInfo) -> Option<String> {
    let declaration = to_codemode_declaration(tool, &[]);
    let output = describe_tool_output(&tool.name, declaration.output_schema.as_ref())?;
    Some(format!(
        "{}\n\nCodemode: `tools.{}(args)` resolves to {output}.",
        tool.description.trim(),
        to_codemode_identifier(&tool.name)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::codemode::tool::DEFAULT_CODEMODE_INLINE_BUDGET;
    use futures::FutureExt as _;
    use rpi_ext_host::types::PendingNamespace;
    use serde_json::json;

    fn tool(
        name: &str,
        description: &str,
        exposure: ToolExposure,
        namespace: Option<ToolNamespace>,
        output_schema: Option<serde_json::Value>,
    ) -> ToolInfo {
        ToolInfo {
            name: name.to_owned(),
            description: description.to_owned(),
            parameters: json!({ "type": "object", "properties": {} }),
            output_schema,
            exposure,
            namespace,
            prompt_guidelines: Vec::new(),
        }
    }

    fn notes() -> ToolNamespace {
        ToolNamespace {
            name: "notes".to_owned(),
            aliases: None,
            description: Some("Shared notes".to_owned()),
            instructions: None,
        }
    }

    fn pending(namespace: ToolNamespace) -> PendingNamespace {
        PendingNamespace {
            namespace,
            ready: futures::future::ready(Ok::<(), String>(()))
                .boxed()
                .shared(),
        }
    }

    #[test]
    fn section_lists_codemode_and_deferred_namespaces_and_names_only_codemode_tools() {
        let tools = vec![
            tool(
                "note_add",
                "Add a note.",
                ToolExposure::Codemode,
                None,
                Some(json!({ "type": "string" })),
            ),
            tool(
                "note_find",
                "Find notes.",
                ToolExposure::Deferred,
                Some(notes()),
                Some(json!({ "type": "string" })),
            ),
        ];
        let section = create_codemode_section(
            &tools,
            &[],
            &HashSet::new(),
            CodemodeMode::On,
            DEFAULT_CODEMODE_INLINE_BUDGET,
        )
        .expect("section");
        assert_eq!(
            section,
            "Tools scripts can call: note_add\nNamespaces of tools scripts can call; a namespace is not a tool, api(\"<namespace>\") shows its tools:\n- notes: Shared notes"
        );
    }

    #[test]
    fn section_marks_a_pending_namespace_as_connecting() {
        let tools = vec![tool(
            "note_add",
            "Add a note.",
            ToolExposure::Codemode,
            None,
            Some(json!({ "type": "string" })),
        )];
        let lab = ToolNamespace {
            name: "lab".to_owned(),
            aliases: None,
            description: Some("Lab tools".to_owned()),
            instructions: None,
        };
        let section = create_codemode_section(
            &tools,
            &[pending(lab)],
            &HashSet::new(),
            CodemodeMode::On,
            0,
        )
        .expect("section");
        assert!(
            section.contains(
                "- lab (connecting: its tools are not listed yet; a call to one by name waits for it): Lab tools"
            ),
            "{section}"
        );
    }

    #[test]
    fn section_inlines_hidden_direct_tools_whatever_the_budget() {
        let mut read = tool(
            "read",
            "Read a file.",
            ToolExposure::Direct,
            None,
            Some(json!({ "type": "string" })),
        );
        read.prompt_guidelines =
            vec!["Use read to examine files instead of cat or sed.".to_owned()];
        let active = HashSet::from(["read".to_owned(), "codemode".to_owned()]);
        let section =
            create_codemode_section(&[read], &[], &active, CodemodeMode::Only, 0).expect("section");
        assert!(section.contains("### `read`"), "{section}");
        assert!(
            section.contains("- Use read to examine files instead of cat or sed."),
            "{section}"
        );
    }

    #[test]
    fn describe_script_call_skips_string_outputs_and_summarizes_the_rest() {
        let echo = tool(
            "echo",
            "Echo text back.\n\nSecond paragraph.",
            ToolExposure::Direct,
            None,
            None,
        );
        assert_eq!(describe_script_call(&echo), None);
        let stats = tool(
            "stats",
            "Return structured stats",
            ToolExposure::Direct,
            None,
            Some(json!({
                "type": "object",
                "properties": { "files": { "type": "number" }, "names": { "type": "array", "items": { "type": "string" } } },
                "required": ["files", "names"]
            })),
        );
        assert_eq!(
            describe_script_call(&stats).as_deref(),
            Some(
                "Return structured stats\n\nCodemode: `tools.stats(args)` resolves to `{ files, names }`."
            )
        );
        let entries = tool(
            "entries",
            "entries tool",
            ToolExposure::Direct,
            None,
            Some(json!({
                "type": "array",
                "items": { "type": "object", "properties": { "id": { "type": "string", "description": "Id" } } }
            })),
        );
        assert_eq!(
            describe_script_call(&entries).as_deref(),
            Some(
                "entries tool\n\nCodemode: `tools.entries(args)` resolves to a value; `await api(\"entries\")` shows its type."
            )
        );
    }

    #[test]
    fn describe_scripts_is_the_fixed_description_with_the_docs_reference() {
        let with_models = describe_scripts(true);
        assert!(
            with_models.starts_with(CODEMODE_DESCRIPTION),
            "{with_models}"
        );
        assert!(
            with_models.contains(
                "`models`: classifiers and image generation, described in the same file."
            ),
            "{with_models}"
        );
        let without_models = describe_scripts(false);
        assert!(!without_models.contains("`models`:"), "{without_models}");
        assert!(without_models.contains("When a script does not work as described: "));
    }
}
