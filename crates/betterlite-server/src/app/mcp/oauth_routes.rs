mod byok;
mod facts;
mod tests;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use betterlite_mcp::oauth_resource::challenge::well_known_root_suffix;
use betterlite_server_mcp::mcp::oauth_protected::ProtectedRoot;
use tokio::time::{Instant, timeout};

use self::facts::Discovery;
use super::oauth_flows::request::take_router;
use super::state::McpState;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{
    body_too_large_response, stage_failure_response, unreadable_body_response,
};
use crate::state::ServerState;
use crate::virtual_key_auth::authenticate;

const READ_TIMEOUT: Duration = Duration::from_secs(30);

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
    routes.merge(protected.router())
}

pub(super) async fn serve(
    State(deadline): State<Duration>,
    mut request: Request,
    next: Next,
) -> Response {
    facts::restore_scheme(&mut request);
    // Discovery tries the host and then the resource path. Leave room for both and the inbound read.
    let budget = deadline.saturating_mul(2).saturating_add(READ_TIMEOUT);
    timeout(budget, next.run(request))
        .await
        .unwrap_or_else(|_elapsed| StatusCode::REQUEST_TIMEOUT.into_response())
}

pub(super) async fn key_for_introspection(
    State(state): State<Arc<ServerState>>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.method() != Method::POST || request.uri().path() != "/introspect" {
        return next.run(request).await;
    }
    let master = state.config.general_settings.master_key.clone();
    request.extensions_mut().insert(Arc::clone(&state));
    // Authentication reads the body before the OAuth flow's own bounded read.
    let limit = max_body_bytes(&request);
    let stream = std::mem::take(request.body_mut());
    match timeout(READ_TIMEOUT, read_body(stream, limit)).await {
        Ok(Ok(bytes)) => *request.body_mut() = Body::from(bytes),
        Ok(Err(BufferError::TooLarge { observed })) => {
            return body_too_large_response(observed, limit);
        }
        Ok(Err(BufferError::Unreadable(_))) => return unreadable_body_response(),
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    }
    let auth = authenticate(state, master, request, next, stage_failure_response);
    Box::pin(auth).await
}
