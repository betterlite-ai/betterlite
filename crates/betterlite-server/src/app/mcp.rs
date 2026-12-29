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

use axum::{Router, middleware::from_fn_with_state};
use betterlite_mcp::server_record::MCPServer;

use self::state::McpState;
use crate::routes::mcp_byok_consent;
use crate::state::ServerState;

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    // the keyed MCP mounts merge here, over the one state this builds first
    let mcp = McpState::shared(state);
    router
        .layer(from_fn_with_state(
            Arc::clone(&state.trusted_network.settings),
            transport::responses::with_caller,
        ))
        .merge(server_admin::routes(&state.shared, &mcp))
        .merge(rest::router(&mcp, state))
        .merge(toolsets::routes(state))
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let router_with_transport = router.merge(transport::routes(state));
    // the consent page is unauthenticated on the GET and checks the UI cookie itself on the POST, so it sits outside the auth layers
    router_with_transport.merge(mcp_byok_consent::routes(state))
}

pub async fn start(state: &Arc<ServerState>) {
    let mcp = McpState::shared(state);
    mcp.transport.start();
    let registry = &mcp.core.registry;
    let servers: Vec<MCPServer> = registry
        .servers
        .read()
        .await
        .get_registry()
        .into_iter()
        .cloned()
        .collect();
    // Registration decides which servers have deferred slots. Priming joins any discovery already in flight.
    registry.slots.prime(&servers);
}
