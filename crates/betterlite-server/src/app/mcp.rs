pub mod catalog;
pub mod core;
pub mod gateway_sessions;
pub mod identity;
pub mod llm_tools;
pub mod oauth_browser;
pub mod oauth_flows;
pub mod oauth_routes;
pub mod python_tools;
pub mod rest;
pub mod server_admin;
pub mod state;
pub mod tokens;
pub mod toolsets;
pub mod transport;
pub mod upstream;
pub mod user_routes;

use std::sync::Arc;

use axum::Router;
use betterlite_mcp::server_record::MCPServer;

use self::state::McpState;
use crate::routes::mcp_byok_consent;
use crate::state::ServerState;

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let mcp = McpState::shared(state);
    // each server write route takes a key, so the admin routes sit inside the auth layers
    router.merge(server_admin::router(&mcp, state))
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let mcp = McpState::shared(state);
    // the consent page is unauthenticated on the GET and checks the UI cookie itself on the POST, so it sits outside the auth layers
    let consent = router.merge(mcp_byok_consent::routes(state, &mcp));
    // MCP clients fetch the discovery documents and the token routes before they hold a key
    consent.merge(oauth_routes::router(&mcp, state))
}

#[cfg_attr(test, mutants::skip)]
pub async fn start(state: &Arc<ServerState>) {
    let mcp = McpState::shared(state);
    let registry = &mcp.core.registry;
    let servers: Vec<MCPServer> = registry
        .servers
        .read()
        .await
        .get_registry()
        .into_iter()
        .cloned()
        .collect();
    // _prime_oauth_discovery after the startup load: discovery runs now only when LITELLM_MCP_OAUTH_DISCOVERY_ON_STARTUP is on
    registry.slots.prime(&servers);
}
