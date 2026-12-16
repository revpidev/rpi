//! How code mode names tools: the identifiers scripts use, and how the names
//! scripts write match tool names.
//!
//! Port of `packages/codemode/src/names.ts` @ Pi v1.10.0 (23b38e60).

/// The identifier a script uses for a tool: characters that are not valid in a
/// JavaScript identifier become `_`. `mcp__docs__search` stays as is,
/// `my-tool` becomes `my_tool`.
///
/// `toCodemodeIdentifier` (names.ts:7-15).
pub fn to_codemode_identifier(name: &str) -> String {
    let mut identifier = String::with_capacity(name.len());
    for ch in name.chars() {
        let valid = if identifier.is_empty() {
            ch.is_ascii_alphabetic() || ch == '_' || ch == '$'
        } else {
            ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
        };
        identifier.push(if valid { ch } else { '_' });
    }
    if identifier.is_empty() {
        identifier.push('_');
    }
    identifier
}

/// A name as code mode compares the names scripts write: lowercase, without
/// punctuation. `Delete-File`, `delete_file` and `deleteFile` compare equal.
/// The sandbox's prelude compares members the same way.
///
/// `comparableName` (names.ts:20-23).
pub fn comparable_name(name: &str) -> String {
    name.chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

/// The tool `name` names among `tools`: the one of that exact name, else the
/// only one equal to it as a [`comparable_name`].
///
/// `findToolNamed` (names.ts:25-32).
pub fn find_tool_named<'a, T>(
    tools: &'a [T],
    name: &str,
    tool_name: impl Fn(&T) -> &str,
) -> Option<&'a T> {
    if let Some(exact) = tools.iter().find(|tool| tool_name(tool) == name) {
        return Some(exact);
    }
    let wanted = comparable_name(name);
    let close: Vec<&T> = tools
        .iter()
        .filter(|tool| comparable_name(tool_name(tool)) == wanted)
        .collect();
    if close.len() == 1 {
        Some(close[0])
    } else {
        None
    }
}

/// The pending namespace a call's name is under: the longest of `namespaces`
/// that `name` starts with, followed by `__`. The sandbox calls a pending
/// namespace's tool by that namespace's name and the rest as the script wrote
/// it.
///
/// `pendingNamespaceOf` (names.ts:37-43).
pub fn pending_namespace_of<'a>(name: &str, namespaces: &'a [String]) -> Option<&'a str> {
    let mut found: Option<&'a str> = None;
    for namespace in namespaces {
        if name.starts_with(&format!("{namespace}__"))
            && found.is_none_or(|current| namespace.len() > current.len())
        {
            found = Some(namespace.as_str());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_matches_upstream_mapping() {
        assert_eq!(
            to_codemode_identifier("mcp__docs__search"),
            "mcp__docs__search"
        );
        assert_eq!(to_codemode_identifier("my-tool"), "my_tool");
        assert_eq!(to_codemode_identifier("a.b.c"), "a_b_c");
        assert_eq!(to_codemode_identifier("9lives"), "_lives");
        assert_eq!(to_codemode_identifier(""), "_");
        assert_eq!(to_codemode_identifier("$ok"), "$ok");
        assert_eq!(to_codemode_identifier("ünïcode"), "_n_code");
    }

    #[test]
    fn comparable_name_strips_punctuation_and_case() {
        assert_eq!(comparable_name("Delete-File"), "deletefile");
        assert_eq!(comparable_name("delete_file"), "deletefile");
        assert_eq!(comparable_name("deleteFile"), "deletefile");
    }

    #[test]
    fn find_tool_named_prefers_exact_and_requires_unique_comparable_match() {
        let tools = vec!["echo", "e-cho", "web-search"];
        assert_eq!(find_tool_named(&tools, "echo", |name| name), Some(&"echo"));
        assert_eq!(
            find_tool_named(&tools, "WebSearch", |name| name),
            Some(&"web-search")
        );
        // Two comparable matches: neither is chosen.
        assert_eq!(find_tool_named(&tools, "Echo", |name| name), None);
    }

    #[test]
    fn pending_namespace_of_picks_the_longest_prefix() {
        let namespaces = vec!["mcp__docs".to_owned(), "mcp__docs__deep".to_owned()];
        assert_eq!(
            pending_namespace_of("mcp__docs__deep__x", &namespaces),
            Some("mcp__docs__deep")
        );
        assert_eq!(
            pending_namespace_of("mcp__docs__search", &namespaces),
            Some("mcp__docs")
        );
        assert_eq!(pending_namespace_of("mcp__docs", &namespaces), None);
        assert_eq!(pending_namespace_of("other__tool", &namespaces), None);
    }
}
