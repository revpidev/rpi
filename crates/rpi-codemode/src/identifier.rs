//! Compatibility re-export of `to_codemode_identifier` (`names.ts` at Pi
//! v1.10.0 supersedes the former `identifier.ts`).

pub use crate::names::to_codemode_identifier;

#[cfg(test)]
mod tests {
    use super::to_codemode_identifier;

    #[test]
    fn matches_upstream_identifier_mapping() {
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
}
