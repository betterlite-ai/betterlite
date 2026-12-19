use super::error::CallError;
use betterlite_config::sections::mcp_env_values::StdioPolicy;
use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::registry::servers::ServerRegistry;
use betterlite_mcp::registry::tool_owner::{
    ToolOwnerLookups as _, ToolOwners, server_exposes_tool,
};
use betterlite_mcp::server_payload::rules::MCP_STDIO_DISABLED_MESSAGE;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::names::add_server_prefix_to_name;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
pub struct Lookup<'registry> {
    pub registry: &'registry ServerRegistry,
    pub owners: &'registry ToolOwners,
    pub policy: &'registry PrefixPolicy,
    pub stdio: &'registry StdioPolicy,
}
pub fn resolve_server<'registry>(
    lookup: &Lookup<'registry>,
    server_name: &str,
    name: &str,
) -> Result<&'registry MCPServer, CallError> {
    let prefixed = add_server_prefix_to_name(name, server_name, &lookup.policy.separator);
    let mapped =
        lookup
            .registry
            .server_for_tool_name(&prefixed, lookup.owners, lookup.policy, lookup.stdio);
    let selected = mapped.or_else(|| {
        lookup
            .registry
            .get_registry()
            .into_iter()
            .find(|candidate| matches_server(candidate, server_name))
    });
    let server = selected
        .or_else(|| {
            lookup
                .registry
                .server_for_tool_name(name, lookup.owners, lookup.policy, lookup.stdio)
                .filter(|candidate| {
                    server_name.is_empty() || matches_server(candidate, server_name)
                })
        })
        .ok_or_else(|| CallError::NotFound(name.to_owned()))?;
    if server.fields.transport == MCPTransport::Stdio && !lookup.stdio.enabled {
        return Err(CallError::Forbidden(MCP_STDIO_DISABLED_MESSAGE));
    }
    if mapped.is_none()
        && selected.is_some()
        && !server_exposes_tool(server, name, lookup.owners, lookup.policy)
    {
        return Err(CallError::NotFound(name.to_owned()));
    }
    Ok(server)
}
fn matches_server(server: &MCPServer, name: &str) -> bool {
    let normalized = name.replace(' ', "_");
    [
        server.fields.alias.as_deref(),
        server.fields.server_name.as_deref(),
        Some(server.fields.name.as_str()),
    ]
    .into_iter()
    .flatten()
    .any(|candidate| !candidate.is_empty() && candidate.replace(' ', "_") == normalized)
}
