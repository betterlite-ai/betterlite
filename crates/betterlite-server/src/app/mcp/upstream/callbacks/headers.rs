use std::collections::BTreeSet;

use betterlite_mcp::request_headers::client_headers::{
    MCP_ACCESS_GROUPS_HEADER, MCP_SERVERS_HEADER,
};

use crate::state::ServerState;

pub(super) async fn exclusions(state: &ServerState, headers: &[(String, String)]) -> Vec<String> {
    let sections = &state.config.sections;
    let settings = &sections.request_headers;
    let mut exempt = BTreeSet::from(["authorization".to_owned()]);
    if let Some(name) = &settings.user_header_name {
        exempt.insert(name.to_lowercase());
    }
    for mapping in &settings.user_header_mappings {
        exempt.insert(mapping.header_name.to_lowercase());
    }
    let registry = state.shared.mcp_registry.servers.read().await;
    let mut excluded = BTreeSet::from([sections.mcp_client_side_auth.header_name.to_lowercase()]);
    if let Some(name) = &sections.request_intake.litellm_key_header_name {
        excluded.insert(name.to_lowercase());
    }
    for server in registry.get_registry() {
        for name in server.fields.extra_headers.iter().flatten() {
            let lower = name.to_lowercase();
            if !exempt.contains(&lower) {
                excluded.insert(lower);
            }
        }
    }
    for (name, _) in headers {
        let lower = name.to_lowercase();
        if lower.starts_with("x-mcp-")
            && !matches!(
                lower.as_str(),
                MCP_SERVERS_HEADER | MCP_ACCESS_GROUPS_HEADER
            )
        {
            excluded.insert(lower);
        }
    }
    excluded.into_iter().collect()
}
