mod byok;
mod facts;
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use betterlite_mcp::oauth_resource::challenge::well_known_root_suffix;
use betterlite_server_mcp::mcp::oauth_protected::ProtectedRoot;
use tokio::time::Instant;

use self::facts::Discovery;
use super::oauth_flows::request::take_router;
use super::state::McpState;
use crate::auth::failures::stage_failure_response;
use crate::routes::with_request_timeout;
use crate::state::ServerState;
use crate::virtual_key_auth::authenticate;

pub(super) fn router(mcp: &McpState, state: &Arc<ServerState>) -> Router {
    let roots = &state.config.sections.request_root_paths;
    let suffix = well_known_root_suffix(&roots.server_root_path);
    let facts = Discovery {
        server: Arc::clone(state),
        settings: Arc::clone(&mcp.core.settings),
    };
    let byok = byok::router(mcp, &facts, suffix);
    let protected = ProtectedRoot {
        registry: Arc::clone(&mcp.core.registry.servers),
        cache: mcp.core.oauth_metadata.clone(),
        upstream: mcp.oauth.flows.0.auth.form.clone(),
        request: facts.clone(),
        gateway: facts,
        well_known_suffix: suffix.to_owned(),
        clock: Instant::now,
    };
    // The root owns the single-use grant guard and its layer binds each request to the flow ports.
    let routes = if let Some(root) = take_router(&mcp.oauth) {
        byok.merge(root)
    } else {
        tracing::error!("MCP OAuth root already mounted for this server");
        byok
    };
    let public = routes
        .merge(protected.router())
        .route_layer(from_fn_with_state(Arc::clone(state), key_for_introspection));
    with_request_timeout(public)
}

async fn key_for_introspection(
    State(state): State<Arc<ServerState>>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.method() != Method::POST || request.uri().path() != "/introspect" {
        return next.run(request).await;
    }
    let master = state.config.general_settings.master_key.clone();
    request.extensions_mut().insert(Arc::clone(&state));
    let auth = authenticate(state, master, request, next, stage_failure_response);
    Box::pin(auth).await
}
