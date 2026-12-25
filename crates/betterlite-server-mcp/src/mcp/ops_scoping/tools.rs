use crate::mcp::catalog_guard::types::MCPTool;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::allowlist::server_applies_tool_allowlist;
use betterlite_mcp::server_utils::names::{add_server_prefix_to_name, match_known_tool_name};
use betterlite_mcp::server_utils::prefixes::{
    PrefixPolicy, get_server_prefix, iter_known_server_prefixes, match_known_server_prefix,
};

#[must_use]
pub fn tool_name_matches(
    name: &str,
    filters: &[String],
    server: &MCPServer,
    policy: &PrefixPolicy,
) -> bool {
    let prefixes = iter_known_server_prefixes(server, policy);
    let stripped = match_known_server_prefix(name, &prefixes, policy);
    let bare = stripped
        .as_ref()
        .map_or(name, |(_, suffix)| suffix.as_str());
    match_known_tool_name(
        bare,
        server.fields.spec_path.is_some(),
        &prefixes,
        &policy.separator,
        filters.iter().map(String::as_str),
    )
    .is_some()
}

pub fn filter_tools(tools: &mut Vec<MCPTool>, server: &MCPServer, policy: &PrefixPolicy) {
    let allowed = server.fields.allowed_tools.as_deref();
    if server_applies_tool_allowlist(server.fields.mcp_info.as_ref(), allowed) {
        tools.retain(|tool| {
            tool_name_matches(&tool.name, allowed.unwrap_or_default(), server, policy)
        });
    }
    if let Some(denied) = server.fields.disallowed_tools.as_deref() {
        tools.retain(|tool| !tool_name_matches(&tool.name, denied, server, policy));
    }
}

pub fn apply_display_names(tools: &mut [MCPTool], server: &MCPServer, policy: &PrefixPolicy) {
    let Some(names) = server.fields.tool_name_to_display_name.as_ref() else {
        return;
    };
    let prefixes = iter_known_server_prefixes(server, policy);
    for tool in tools {
        let stripped = match_known_server_prefix(&tool.name, &prefixes, policy);
        let lookup = stripped
            .as_ref()
            .map_or(tool.name.as_str(), |(_, suffix)| suffix.as_str());
        let key = if lookup.is_empty() {
            &tool.name
        } else {
            lookup
        };
        if let Some(display) = names.get(key) {
            tool.name.clone_from(display);
        }
    }
}

#[must_use]
pub fn resolve_display_name(name: &str, servers: &[MCPServer], policy: &PrefixPolicy) -> String {
    for server in servers {
        if let Some(names) = &server.fields.tool_name_to_display_name {
            // B8195 deliberately uses sorted original names for collisions; storage has already lost insertion order.
            if let Some((original, _)) = names.iter().find(|(_, display)| display.as_str() == name)
            {
                return add_server_prefix_to_name(
                    original,
                    &get_server_prefix(server, policy),
                    &policy.separator,
                );
            }
        }
    }
    name.to_owned()
}
