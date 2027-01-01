mod byok;
mod facts;
mod tests;

use std::mem;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use betterlite_mcp::oauth_resource::challenge::well_known_root_suffix;
use betterlite_server_mcp::mcp::oauth_protected::{
    GetFailure, ProtectedRoot, UpstreamGet, UpstreamReply,
};
use futures_util::future::{Either, select};
use opentelemetry::{Context, context::FutureExt as _};
use tokio::sync::Notify;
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
    let sink = byok::Credentials::from_state(mcp, state);
    let byok = byok::router(&facts, suffix, sink);
    let protected = ProtectedRoot {
        registry: Arc::clone(&mcp.core.registry.servers),
        cache: mcp.core.oauth_metadata.clone(),
        upstream: Metadata(mcp.oauth.flows.0.auth.form.clone()),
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

struct FetchStart(Notify);

struct Metadata<U>(U);

impl<U: UpstreamGet> UpstreamGet for Metadata<U> {
    async fn get(&self, url: &str, accept: &str) -> Result<UpstreamReply, GetFailure> {
        // The first GET means ProtectedRoot has acquired the slot and found no cached document.
        Context::map_current(|context| {
            if let Some(start) = context.get::<Arc<FetchStart>>() {
                start.0.notify_one();
            }
        });
        self.0.get(url, accept).await
    }
}

pub(super) async fn serve(
    State(deadline): State<Duration>,
    mut request: Request,
    next: Next,
) -> Response {
    facts::restore_scheme(&mut request);
    // The slot wait and the caller's own host and path attempts each get a bounded window.
    let budget = deadline.saturating_mul(2).saturating_add(READ_TIMEOUT);
    let expired = |_elapsed| StatusCode::REQUEST_TIMEOUT.into_response();
    if !request
        .uri()
        .path()
        .starts_with("/.well-known/oauth-protected-resource")
    {
        return timeout(budget, next.run(request))
            .await
            .unwrap_or_else(expired);
    }
    let start = Arc::new(FetchStart(Notify::new()));
    let context = Context::current_with_value(Arc::clone(&start));
    let handler = Box::pin(next.run(request).with_context(context));
    let waiting = select(Box::pin(start.0.notified()), handler);
    match timeout(budget, waiting).await {
        Ok(Either::Left(((), fetching))) => timeout(budget, fetching).await.unwrap_or_else(expired),
        Ok(Either::Right((reply, _))) => reply,
        Err(elapsed) => expired(elapsed),
    }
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
    let stream = mem::take(request.body_mut());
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
