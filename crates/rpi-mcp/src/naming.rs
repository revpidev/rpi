use sha2::Digest;

pub const MAX_TOOL_NAME_LENGTH: usize = 64;

pub fn create_mcp_tool_name(server: &str, tool: &str, is_taken: impl Fn(&str) -> bool) -> String {
    let name: String = format!("mcp__{server}__{tool}")
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect();
    if name.len() <= MAX_TOOL_NAME_LENGTH && !is_taken(&name) {
        return name;
    }
    let digest = sha2::Sha256::digest(format!("{server}\0{tool}").as_bytes());
    let hash: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let hash = &hash[..8];
    let keep = (MAX_TOOL_NAME_LENGTH - hash.len() - 1).min(name.len());
    format!("{}_{hash}", &name[..keep])
}

pub fn mcp_namespace(server: &str) -> String {
    format!("mcp__{}", server.replace('-', "_"))
}

/// `mcpServerSummary` (naming.ts:41): a server's one-line summary for the
/// system prompt: the first line of its configured `description`, else of the
/// instructions it sent in `initialize`; empty when it has neither. Heading
/// lines that end in `:` ("Azure MCP server usage rules:") are skipped when a
/// line follows.
pub fn mcp_server_summary(description: Option<&str>, instructions: Option<&str>) -> String {
    let source = description
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .or_else(|| instructions.map(str::trim).filter(|text| !text.is_empty()))
        .unwrap_or("");
    let lines: Vec<&str> = source.split('\n').map(str::trim).collect();
    lines
        .iter()
        .find(|line| !line.is_empty() && !line.ends_with(':'))
        .or_else(|| lines.first())
        .copied()
        .unwrap_or("")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sanitize_hash_and_collide_deterministically() {
        assert_eq!(
            create_mcp_tool_name("dev-radius", "read", |_| false),
            "mcp__dev_radius__read"
        );
        let taken = create_mcp_tool_name("s", "read", |_| true);
        assert!(taken.starts_with("mcp__s__read_"));
        assert_eq!(taken.len(), "mcp__s__read".len() + 9);
        let long = create_mcp_tool_name("s", &"x".repeat(100), |_| false);
        assert_eq!(long.len(), MAX_TOOL_NAME_LENGTH);
        assert_eq!(mcp_namespace("dev-radius"), "mcp__dev_radius");
    }

    #[test]
    fn summaries_take_first_line_and_skip_colon_headings() {
        assert_eq!(
            mcp_server_summary(Some(" Docs search.\nMore. "), Some("Ignored.")),
            "Docs search."
        );
        assert_eq!(
            mcp_server_summary(
                None,
                Some("\n  Web search for current information.\nDetails.")
            ),
            "Web search for current information."
        );
        assert_eq!(
            mcp_server_summary(Some("  "), Some("From instructions.")),
            "From instructions."
        );
        assert_eq!(mcp_server_summary(None, None), "");
        assert_eq!(
            mcp_server_summary(
                None,
                Some("Azure MCP server usage rules:\n- Use azd for deployments.")
            ),
            "- Use azd for deployments."
        );
        assert_eq!(
            mcp_server_summary(None, Some("Only a heading:")),
            "Only a heading:"
        );
    }
}
