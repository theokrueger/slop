//! MCP tool naming, matching pi's `mcp__<server>__<tool>` scheme.

use std::collections::HashMap;

use sha2::{Digest, Sha256};

const MAX_TOOL_NAME_LENGTH: usize = 64;

/// Namespace of a server's tools: `mcp__<server>` with `-` replaced by `_`.
pub fn mcp_namespace(server: &str) -> String {
    format!("mcp__{}", server.replace('-', "_"))
}

fn hash_suffix(server: &str, tool: &str) -> String {
    let digest = Sha256::digest(format!("{server}\0{tool}").as_bytes());
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    hex[..8].to_owned()
}

/// Resolve provider-safe tool names for one server. Tools whose sanitized
/// names collide, or that are too long, all get a deterministic hash suffix.
pub fn server_tool_names(server: &str, tools: &[String]) -> HashMap<String, String> {
    let specs = tools
        .iter()
        .map(|tool| (tool.clone(), tool.clone(), true, true))
        .collect::<Vec<_>>();
    server_tool_names_with_prefixes(server, &specs)
}

/// Resolve exposed tool names with per-tool prefix toggles. Each tuple is
/// `(raw_name, effective_base, mcp_prefix, provider_prefix)`. Raw names key
/// the result and seed collision hashes, while effective bases form the name.
pub fn server_tool_names_with_prefixes(
    server: &str,
    tools: &[(String, String, bool, bool)],
) -> HashMap<String, String> {
    let plain_name = |base: &str, mcp_prefix: bool, provider_prefix: bool| {
        let mut plain = String::new();
        if mcp_prefix {
            plain.push_str("mcp__");
        }
        if provider_prefix {
            plain.push_str(server);
            plain.push_str("__");
        }
        plain.push_str(base);
        plain.replace(
            |character: char| !(character.is_ascii_alphanumeric() || character == '_'),
            "_",
        )
    };
    let mut plain_counts = HashMap::<String, usize>::new();
    for (_, base, mcp_prefix, provider_prefix) in tools {
        let plain = plain_name(base, *mcp_prefix, *provider_prefix);
        *plain_counts.entry(plain).or_default() += 1;
    }
    let mut names = HashMap::new();
    for (raw, base, mcp_prefix, provider_prefix) in tools {
        let plain = plain_name(base, *mcp_prefix, *provider_prefix);
        let unique_plain = plain.len() <= MAX_TOOL_NAME_LENGTH
            && plain_counts.get(&plain).copied().unwrap_or(0) == 1;
        let name = if unique_plain {
            plain
        } else {
            let hash = hash_suffix(server, raw);
            let prefix_length = MAX_TOOL_NAME_LENGTH - hash.len() - 1;
            format!("{}_{}", &plain[..prefix_length.min(plain.len())], hash)
        };
        names.insert(raw.clone(), name);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_dashes_and_keeps_short_names() {
        let names = server_tool_names("dev-radius", &["search_code".into()]);
        assert_eq!(names["search_code"], "mcp__dev_radius__search_code");
        assert_eq!(mcp_namespace("dev-radius"), "mcp__dev_radius");
    }

    #[test]
    fn colliding_sanitized_names_all_get_hashes() {
        let names = server_tool_names("s", &["a-b".into(), "a_b".into(), "plain".into()]);
        assert_ne!(names["a-b"], names["a_b"]);
        assert!(names["a-b"].starts_with("mcp__s__a_b_"));
        assert!(names["a-b"].len() <= 64);
        assert_eq!(names["a-b"].len(), "mcp__s__a_b_".len() + 8);
        assert_eq!(names["plain"], "mcp__s__plain");
    }

    #[test]
    fn hashes_long_names_within_provider_limit() {
        let long = "x".repeat(80);
        let names = server_tool_names("server", std::slice::from_ref(&long));
        assert_eq!(names[&long].len(), 64);
        assert!(names[&long].starts_with("mcp__server__"));
        let names_again = server_tool_names("server", std::slice::from_ref(&long));
        assert_eq!(names[&long], names_again[&long]);
    }
    #[test]
    fn prefix_toggles_can_omit_mcp_and_provider_segments() {
        let specs = vec![
            ("raw".into(), "name".into(), true, true),
            ("raw2".into(), "name2".into(), true, false),
            ("raw3".into(), "name3".into(), false, true),
            ("raw4".into(), "name4".into(), false, false),
        ];
        let names = server_tool_names_with_prefixes("dev-radius", &specs);
        assert_eq!(names["raw"], "mcp__dev_radius__name");
        assert_eq!(names["raw2"], "mcp__name2");
        assert_eq!(names["raw3"], "dev_radius__name3");
        assert_eq!(names["raw4"], "name4");
    }
}
