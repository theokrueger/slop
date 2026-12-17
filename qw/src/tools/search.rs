//! Search the run's catalog of on-demand MCP declarations.

use serde::Deserialize;
use serde_json::json;

use super::{ToolResult, ToolSpec};

pub(super) const NAME: &str = "tool_search";
const DEFAULT_LIMIT: usize = 5;
const MAX_LIMIT: usize = 10;
const MAX_QUERY_CHARS: usize = 256;
const MAX_DESCRIPTION_CHARS: usize = 200;

pub(super) fn spec() -> ToolSpec {
    ToolSpec {
        name: NAME.into(),
        description: "Find MCP tools by name, server, or what they do. Matching tools are available to call on the next model request; this tool does not execute them.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": format!("Keywords for the tool or task (up to {MAX_QUERY_CHARS} characters)")},
                "limit": {"type": "integer", "description": format!("Maximum matches, 1–{MAX_LIMIT} (default {DEFAULT_LIMIT})")}
            },
            "required": ["query"]
        }),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    limit: Option<usize>,
}

pub(super) fn find<'a>(
    arguments: &str,
    tools: impl IntoIterator<Item = &'a ToolSpec>,
) -> Result<Vec<&'a ToolSpec>, String> {
    let SearchArgs { query, limit } = serde_json::from_str(arguments)
        .map_err(|error| format!("tool_search: invalid arguments: {error}"))?;
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(format!(
            "tool_search: limit must be between 1 and {MAX_LIMIT}"
        ));
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(format!(
            "tool_search: query exceeds {MAX_QUERY_CHARS} characters"
        ));
    }
    let query = query.trim().to_lowercase();
    let mut terms = words(&query).collect::<Vec<_>>();
    terms.sort_unstable();
    terms.dedup();
    if terms.is_empty() {
        return Err("tool_search: query must contain at least one letter or digit".into());
    }

    let mut matches = tools
        .into_iter()
        .filter_map(|tool| {
            let name = tool.name.to_lowercase();
            let description = tool.description.to_lowercase();
            let name_words = words(&name).collect::<Vec<_>>();
            let description_words = words(&description).collect::<Vec<_>>();
            let mut matched = 0;
            let mut weight = 0;
            for term in &terms {
                let score = if name_words.contains(term) {
                    4
                } else if description_words.contains(term) {
                    2
                } else if name_words.iter().any(|word| word.starts_with(term)) {
                    1
                } else {
                    continue;
                };
                matched += 1;
                weight += score;
            }
            let exact = query == name
                || name
                    .rsplit_once("__")
                    .is_some_and(|(_, tool)| tool == query);
            (matched > 0).then_some((exact, matched, weight, tool))
        })
        .collect::<Vec<_>>();
    matches.sort_unstable_by(|a, b| {
        (b.0, b.1, b.2)
            .cmp(&(a.0, a.1, a.2))
            .then_with(|| a.3.name.cmp(&b.3.name))
    });
    Ok(matches
        .into_iter()
        .take(limit)
        .map(|(_, _, _, tool)| tool)
        .collect())
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| !term.is_empty())
}

pub(super) fn result(matches: &[&ToolSpec]) -> ToolResult {
    let tools = matches
        .iter()
        .map(|tool| {
            let mut chars = tool.description.trim().chars();
            let mut description = chars
                .by_ref()
                .take(MAX_DESCRIPTION_CHARS)
                .collect::<String>();
            if chars.next().is_some() {
                description.push('…');
            }
            json!({"name": tool.name, "description": description})
        })
        .collect::<Vec<_>>();
    let message = if tools.is_empty() {
        "No matching tools. Try different keywords."
    } else {
        "Matching tools are available on the next model request."
    };
    ToolResult {
        output: json!({"tools": tools, "message": message}).to_string(),
        images: Vec::new(),
        is_error: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, description: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: description.into(),
            parameters: json!({"type": "object"}),
        }
    }

    #[test]
    fn ranks_matches_by_name_and_description_and_respects_limit() {
        let tools = [
            tool("mcp__docs__list", "List GitHub documents"),
            tool("mcp__github__issues", "List issues"),
            tool("mcp__github__pull_requests", "Get a pull request"),
        ];
        assert_eq!(
            find(r#"{"query": "GITHUB issues", "limit": 1}"#, &tools).unwrap(),
            [&tools[1]]
        );
        assert_eq!(
            find(r#"{"query": "mcp__github__pull_requests"}"#, &tools).unwrap()[0],
            &tools[2]
        );
        assert!(
            find(r#"{"query": "unrelated"}"#, &tools)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rejects_empty_queries_and_out_of_range_limits() {
        assert!(find(r#"{"query": " "}"#, &[]).is_err());
        assert!(find(r#"{"query": "docs", "limit": 0}"#, &[]).is_err());
        assert!(find(r#"{"query": "docs", "limit": 11}"#, &[]).is_err());
    }
}
