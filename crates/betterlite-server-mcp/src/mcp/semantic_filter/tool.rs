use std::collections::BTreeSet;

use betterlite_mcp::wire_compat::result_conversion::GatewayTool;
use indexmap::IndexMap;

// the (name, description) pair LiteLLM's _extract_tool_info reads from an MCP tool or an OpenAI function dict
pub trait SemanticTool {
    fn name(&self) -> &str;
    fn description(&self) -> String;
}

impl SemanticTool for GatewayTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> String {
        self.description
            .clone()
            .unwrap_or_else(|| self.name.clone())
    }
}

// _name_matches_canonical: an exact name, or a client prefix followed by `_` or `-` and the canonical name; the canonical name itself must contain the configured separator, so an unrelated local function whose name merely ends_with the same characters is not taken for an MCP tool.
#[must_use]
pub fn name_matches_canonical(client_name: &str, canonical_name: &str, separator: &str) -> bool {
    if client_name == canonical_name {
        return true;
    }
    if !canonical_name.contains(separator) {
        return false;
    }
    let canonical_chars = canonical_name.chars().count();
    let client_chars = client_name.chars().count();
    if client_chars <= canonical_chars || !client_name.ends_with(canonical_name) {
        return false;
    }
    let boundary = client_name.chars().rev().nth(canonical_chars);
    matches!(boundary, Some('_' | '-'))
}

// _get_tools_by_names: exact client-facing name first, then the shortest suffix match, in router order; the source deduplicates by object identity, and a borrowed slice holds each object at most once, so the source index is the identity here.
pub(crate) fn tools_by_names<T>(
    tool_names: &[String],
    available_tools: &[T],
    prefix_separator: &str,
) -> Vec<T>
where
    T: SemanticTool + Clone,
{
    let mut available_by_name: IndexMap<&str, usize> = IndexMap::new();
    for (index, tool) in available_tools.iter().enumerate() {
        let client_name = tool.name();
        if !client_name.is_empty() && !available_by_name.contains_key(client_name) {
            available_by_name.insert(client_name, index);
        }
    }
    let mut matched = Vec::new();
    let mut used = BTreeSet::new();
    for canonical in tool_names {
        let mut selected = available_by_name.get(canonical.as_str()).copied();
        if selected.is_none() {
            selected = shortest_suffix_match(&available_by_name, canonical, prefix_separator);
        }
        if let Some(index) = selected
            && used.insert(index)
            && let Some(tool) = available_tools.get(index)
        {
            matched.push(tool.clone());
        }
    }
    matched
}

fn shortest_suffix_match(
    available: &IndexMap<&str, usize>,
    canonical: &str,
    separator: &str,
) -> Option<usize> {
    let mut best: Option<(&str, usize)> = None;
    for (client_name, index) in available {
        if !name_matches_canonical(client_name, canonical, separator) {
            continue;
        }
        let shorter = best
            .is_none_or(|(best_name, _)| client_name.chars().count() < best_name.chars().count());
        if shorter {
            best = Some((client_name, *index));
        }
    }
    best.map(|(_, index)| index)
}
