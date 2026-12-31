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
use axum::extract::{MatchedPath, Request};
use axum::middleware::from_fn_with_state;
use axum::{http::Method, routing::any};
use betterlite_mcp::server_record::MCPServer;
use tower::ServiceExt as _;

use self::state::McpState;
use crate::state::ServerState;

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    // the keyed MCP mounts merge here, over the one state this builds first
    let mcp = McpState::shared(state);
    router
        .merge(server_admin::routes(&state.shared, &mcp))
        .merge(rest::router(&mcp, state))
        .merge(toolsets::routes(state))
        .merge(user_routes::routes(&mcp, state))
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let mcp = McpState::shared(state);
    let oauth = oauth_routes::router(&mcp, state);
    let serve = from_fn_with_state(mcp.oauth.flows.0.auth.form.deadline, oauth_routes::serve);
    let auth = from_fn_with_state(Arc::clone(state), oauth_routes::key_for_introspection);
    let public = oauth
        .route_layer(auth)
        .route_layer(serve)
        .merge(oauth_browser::router(&mcp, state));
    let transport = transport::routes(state);
    // Axum prefers /mcp/{*rest} over the named OAuth routes, regardless of merge order.
    let overlap = |method: Method| {
        let named = public.clone();
        let stream = transport.clone();
        any(move |mut request: Request| {
            let _previous = request.extensions_mut().remove::<MatchedPath>();
            let is_oauth = request.method() == method;
            let routes = if is_oauth { named } else { stream };
            routes.oneshot(request)
        })
    };
    router
        .route("/mcp/authorize", overlap(Method::GET))
        .route("/mcp/token", overlap(Method::POST))
        .route("/mcp/register", overlap(Method::POST))
        .merge(public)
        .merge(transport)
}

pub async fn start(state: &Arc<ServerState>) {
    user_routes::invalidation::watch_tokens(state);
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
