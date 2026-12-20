use crate::mcp::catalog_guard::types::MCPTool;
use betterlite_mcp::faults::list_outcomes::{AggregateToolListing, ServerOutcome};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::{
    PrefixPolicy, get_server_prefix, iter_known_server_prefixes, match_known_server_prefix,
};
use betterlite_mcp::tool_access::checks::tool_is_granted;
use indexmap::IndexMap;

#[must_use]
pub fn aggregate_server_key(server: &MCPServer, policy: &PrefixPolicy) -> String {
    let prefix = get_server_prefix(server, policy);
    if prefix.is_empty() {
        "unknown".to_owned()
    } else {
        prefix
    }
}

pub fn filter_permissions(
    tools: &mut Vec<MCPTool>,
    server: &MCPServer,
    policy: &PrefixPolicy,
    allowed: Option<&[String]>,
) {
    let prefixes = iter_known_server_prefixes(server, policy);
    tools.retain(|tool| {
        let stripped = match_known_server_prefix(&tool.name, &prefixes, policy);
        let bare = stripped
            .as_ref()
            .map_or(tool.name.as_str(), |(_, suffix)| suffix.as_str());
        tool_is_granted(bare, allowed)
    });
}

#[must_use]
pub fn merge_tools(
    results: Vec<(String, Vec<MCPTool>, ServerOutcome)>,
) -> AggregateToolListing<MCPTool> {
    let mut tools = Vec::new();
    let mut outcomes = IndexMap::new();
    for (key, entries, outcome) in results {
        tools.extend(entries);
        if outcomes.insert(key.clone(), outcome).is_some() {
            tracing::warn!(
                server = key,
                "MCP listing outcome replaced for duplicate display prefix"
            );
        }
    }
    AggregateToolListing {
        tools,
        outcomes: outcomes.into_iter().collect(),
    }
}
