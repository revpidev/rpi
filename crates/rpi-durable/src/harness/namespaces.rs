//! The tool namespaces extensions declare, which code mode lists and the tool
//! task reads to know which are pending (port of
//! `packages/durable/src/harness/namespaces.ts` @ `23b38e60`, v1.10.0).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::harness::types::{Extension, ToolNamespace};

/// The namespaces the extensions declare, theirs (`namespace`, `namespaces`)
/// and their tools' own, by name (the first declaration of a name wins),
/// sorted by name. As in `rpi_codemode::discovery`, ASCII names compare
/// case-insensitively first (JS `localeCompare` order), with ties in code-point
/// order.
pub fn declared_namespaces(extensions: &[Arc<Extension>]) -> Vec<ToolNamespace> {
    let mut by_name: BTreeMap<String, ToolNamespace> = BTreeMap::new();
    let mut declare = |namespace: Option<&ToolNamespace>| {
        if let Some(namespace) = namespace
            && !by_name.contains_key(&namespace.name)
        {
            by_name.insert(namespace.name.clone(), namespace.clone());
        }
    };
    for extension in extensions {
        declare(extension.namespace.as_ref());
        for namespace in &extension.namespaces {
            declare(Some(namespace));
        }
        for tool in &extension.tools {
            declare(tool.namespace.as_ref());
        }
    }
    let mut namespaces: Vec<ToolNamespace> = by_name.into_values().collect();
    namespaces.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    namespaces
}

/// The names of the declared namespaces that are pending
/// (`ToolNamespace.pending`: their tools may still arrive).
pub fn pending_namespaces(extensions: &[Arc<Extension>]) -> Vec<String> {
    declared_namespaces(extensions)
        .into_iter()
        .filter(|namespace| namespace.pending == Some(true))
        .map(|namespace| namespace.name)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn namespace(name: &str, pending: bool) -> ToolNamespace {
        ToolNamespace {
            name: name.to_string(),
            description: format!("{name} namespace"),
            instructions: None,
            pending: pending.then_some(true),
        }
    }

    fn tool(
        name: &str,
        namespace: Option<ToolNamespace>,
    ) -> crate::harness::types::ToolRegistration {
        crate::harness::types::ToolRegistration {
            tool: rpi_ai::types::Tool {
                name: name.to_string(),
                description: name.to_string(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                constrained_sampling: None,
            },
            namespace,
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

    struct Noop;
    #[async_trait::async_trait]
    impl crate::harness::types::ToolExecute for Noop {
        async fn execute_result(
            &self,
            _args: crate::chord::json::JsonObject,
            _api: &dyn crate::harness::types::ToolExecutionApi,
            _context: &crate::chord::context::Context,
        ) -> Result<
            crate::harness::types::ToolExecutionResult,
            crate::harness::types::ToolExecuteError,
        > {
            Ok(Default::default())
        }
    }

    #[test]
    fn declared_namespaces_collects_extension_namespaces_tools_and_first_declaration_wins() {
        let first = Arc::new(Extension {
            name: "first".to_string(),
            namespace: Some(namespace("mcp__a", true)),
            namespaces: vec![namespace("mcp__b", false)],
            tools: vec![
                tool("plain", None),
                tool("mcp__c__run", Some(namespace("mcp__c", true))),
                tool("mcp__a__other", Some(namespace("mcp__a", false))),
            ],
            ..Extension::default()
        });
        let second = Arc::new(Extension {
            name: "second".to_string(),
            namespace: Some(namespace("mcp__b", true)),
            namespaces: vec![namespace("mcp__d", true)],
            tools: Vec::new(),
            ..Extension::default()
        });
        let declared = declared_namespaces(&[first, second]);
        let names: Vec<&str> = declared
            .iter()
            .map(|namespace| namespace.name.as_str())
            .collect();
        assert_eq!(names, vec!["mcp__a", "mcp__b", "mcp__c", "mcp__d"]);
        let pending = pending_namespaces(&[]);
        assert!(pending.is_empty());
    }

    #[test]
    fn declared_namespaces_sorts_case_insensitively_with_code_point_ties() {
        let extension = Arc::new(Extension {
            name: "mixed".to_string(),
            namespace: Some(namespace("mcp__B", false)),
            namespaces: vec![
                namespace("mcp__a", false),
                namespace("Mcp__A", false),
                namespace("mcp__b", false),
            ],
            tools: Vec::new(),
            ..Extension::default()
        });
        let names: Vec<String> = declared_namespaces(&[extension])
            .into_iter()
            .map(|namespace| namespace.name)
            .collect();
        assert_eq!(
            names,
            vec![
                "Mcp__A".to_string(),
                "mcp__a".to_string(),
                "mcp__B".to_string(),
                "mcp__b".to_string()
            ]
        );
    }

    #[test]
    fn pending_namespaces_returns_the_pending_declarations_in_name_order() {
        let extension = Arc::new(Extension {
            name: "ext".to_string(),
            namespace: Some(namespace("mcp__b", true)),
            namespaces: vec![namespace("mcp__a", true), namespace("mcp__c", false)],
            tools: vec![tool("mcp__d__run", Some(namespace("mcp__d", true)))],
            ..Extension::default()
        });
        assert_eq!(
            pending_namespaces(&[extension]),
            vec![
                "mcp__a".to_string(),
                "mcp__b".to_string(),
                "mcp__d".to_string()
            ]
        );
    }
}
