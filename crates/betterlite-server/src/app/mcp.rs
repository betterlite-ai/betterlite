pub mod catalog;
pub mod core;
mod gateway_parity;
pub mod gateway_sessions;
pub mod identity;
pub mod llm_tools;
pub mod oauth_browser;
pub mod oauth_flows;
pub mod oauth_routes;
pub mod python_tools;
pub mod rest;
pub mod semantic_filter;
pub mod server_admin;
pub mod state;
pub mod tokens;
pub mod toolsets;
pub mod transport;
pub mod upstream;
pub mod user_routes;

use std::sync::Arc;

use axum::extract::{MatchedPath, Request};
use axum::http::Method;
use axum::middleware::from_fn_with_state;
use axum::routing::{any, delete_service};
use axum::{Extension, Router};
use betterlite_mcp::server_record::MCPServer;
use tower::ServiceExt as _;

use self::state::McpState;
use crate::state::ServerState;

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let mcp = McpState::shared(state);
    let keyed = [
        server_management(state, &mcp),
        rest::router(&mcp, state),
        toolsets::routes(state),
        gateway_sessions::routes(state),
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
    let public = layered_oauth(state, &mcp).merge(oauth_browser::router(&mcp, state));
    let mut transport = transport::routes(state);
    if let Ok(Some(runtime)) = &state.callback_loggers.runtime {
        transport = transport.layer(Extension(Arc::clone(&runtime.scope)));
    }
    // Axum prefers /mcp/{*rest} over the named OAuth routes, regardless of merge order.
    let overlap = |method: Method| {
        let named = public.clone();
        let stream = transport.clone();
        any(move |mut request: Request| {
            let _previous = request.extensions_mut().remove::<MatchedPath>();
            let is_oauth = request.method() == method;
            let matched = if is_oauth { named } else { stream };
            matched.oneshot(request)
        })
    };
    router
        .route("/mcp/authorize", overlap(Method::GET))
        .route("/mcp/token", overlap(Method::POST))
        .route("/mcp/register", overlap(Method::POST))
        .merge(public)
        .merge(transport)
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
    semantic_filter::start(state).await;
}
