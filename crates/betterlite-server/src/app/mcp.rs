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
use axum::middleware::from_fn_with_state;
use axum::routing::delete_service;
use betterlite_mcp::server_record::MCPServer;

use self::state::McpState;
use crate::state::ServerState;

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let mcp = McpState::shared(state);
    let keyed = [
        server_management(state, &mcp),
        rest::router(&mcp, state),
        toolsets::routes(state),
        user_routes::routes(&mcp, state),
    ];
    keyed.into_iter().fold(router, Router::merge)
}

fn server_management(state: &Arc<ServerState>, mcp: &Arc<McpState>) -> Router {
    let admin = server_admin::routes(&state.shared, mcp);
    let mut routes = catalog::review::routes(state, mcp);
    // Axum picks a literal before looking at the method. These literals are also valid server IDs.
    for path in [
        "/v1/mcp/server/register",
        "/v1/mcp/server/submissions",
        "/v1/mcp/server/health",
    ] {
        routes = routes.route(path, delete_service(admin.clone()));
    }
    routes.merge(admin)
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let mcp = McpState::shared(state);
    router
        .merge(layered_oauth(state, &mcp))
        .merge(oauth_browser::router(&mcp, state))
        .merge(catalog::views::routes(state, &mcp))
}

fn layered_oauth(state: &Arc<ServerState>, mcp: &Arc<McpState>) -> Router {
    let serve = from_fn_with_state(mcp.oauth.flows.0.auth.form.deadline, oauth_routes::serve);
    let auth = from_fn_with_state(Arc::clone(state), oauth_routes::key_for_introspection);
    oauth_routes::router(mcp, state)
        .route_layer(auth)
        .route_layer(serve)
}

pub async fn start(state: &Arc<ServerState>) {
    user_routes::invalidation::watch_tokens(state);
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
    // Registration decides which servers have deferred slots. Priming joins any discovery already in flight.
    registry.slots.prime(&servers);
}
