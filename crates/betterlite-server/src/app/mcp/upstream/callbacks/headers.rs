use std::collections::BTreeSet;

use betterlite_mcp::request_headers::client_headers::{
    MCP_ACCESS_GROUPS_HEADER, MCP_SERVERS_HEADER,
};

use crate::state::ServerState;

pub(super) async fn exclusions(state: &ServerState, headers: &[(String, String)]) -> Vec<String> {
    let sections = &state.config.sections;
    let exempt = identity_headers(state);
    let registry = state.shared.mcp_registry.servers.read().await;
    let mut excluded = registry
        .get_registry()
        .into_iter()
        .flat_map(|server| server.fields.extra_headers.iter().flatten())
        .map(|name| name.to_lowercase())
        .filter(|name| !exempt.contains(name))
        .collect::<BTreeSet<_>>();
    drop(registry);
    excluded.insert(sections.mcp_client_side_auth.header_name.to_lowercase());
    excluded.extend(
        sections
            .request_intake
            .litellm_key_header_name
            .iter()
            .map(|name| name.to_lowercase()),
    );
    excluded.extend(
        headers
            .iter()
            .map(|(name, _)| name.to_lowercase())
            .filter(|name| {
                name.starts_with("x-mcp-")
                    && !matches!(name.as_str(), MCP_SERVERS_HEADER | MCP_ACCESS_GROUPS_HEADER)
            }),
    );
    excluded.into_iter().collect()
}

// Forwarding a configured identity claim must not hide it from user attribution.
fn identity_headers(state: &ServerState) -> BTreeSet<String> {
    let settings = &state.config.sections.request_headers;
    let mut exempt = BTreeSet::from(["authorization".to_owned()]);
    exempt.extend(
        settings
            .user_header_name
            .iter()
            .map(|name| name.to_lowercase()),
    );
    exempt.extend(
        settings
            .user_header_mappings
            .iter()
            .map(|mapping| mapping.header_name.to_lowercase()),
    );
    exempt
}
