mod ports;
mod tests;

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Request, State},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse as _, Response},
};
use betterlite_db::oauth_token_resolution::TOKEN_EXPIRY_BUFFER_SECONDS;
use betterlite_error::envelope::DetailBody;
use betterlite_mcp::{
    gateway_dcr::single_use::{ClaimAuthority, SingleUseGuard},
    registry::servers::SharedRegistry,
};
use betterlite_server_mcp::mcp::{
    oauth_browser::{AUTHORIZE_COMPLETE_PATH, AUTHORIZE_FLOW_PATH, OauthBrowser},
    oauth_routes::OauthRoutes,
    oauth_sessions::route::SessionRoute,
};
use tokio::sync::RwLock;
use tower::ServiceExt as _;

use self::ports::{Claims, Reachability, Redirects, TemporaryServers};
use super::identity::access::registry::snapshot;
use super::oauth_flows::{gateway::claim_authority, request::with_request_context};
use super::state::McpState;
use crate::routes::{
    key_auth::with_key_auth, team_create::engine::fresh_cipher, with_request_timeout,
};
use crate::state::ServerState;

pub(super) fn router(mcp: &McpState, state: &Arc<ServerState>) -> Router {
    let oauth = &mcp.oauth;
    let registry = &mcp.core.registry.servers;
    let session = SessionRoute {
        store: Arc::clone(&mcp.tokens.sessions),
        registry: Arc::clone(registry),
        rules: mcp.core.payload.as_ref().clone(),
    };
    let management = OauthRoutes {
        flows: oauth.flows.clone(),
        route_auth: oauth.route_auth.clone(),
        sessions: TemporaryServers(Arc::clone(&mcp.tokens.sessions)),
        registry: Arc::clone(registry),
        master_key: state.config.general_settings.master_key.clone(),
        clock: Arc::clone(&oauth.flows.0.auth.clock),
    };
    let context = from_fn_with_state(Arc::clone(&oauth.base), with_request_context);
    let claims = Claims(Arc::new(claim_authority(oauth.redis.as_ref())));
    let access = Reachability {
        flows: oauth.flows.clone(),
        failure: Arc::default(),
    };
    let public = browser(mcp, state, Arc::clone(registry), claims.clone(), access)
        .route_layer(from_fn_with_state(claims, connect))
        .merge(management.router())
        .route_layer(context)
        .route_layer(Extension(Arc::clone(state)));
    // Only session creation needs the key layer. Browser navigation can authenticate by cookie.
    with_request_timeout(with_key_auth(session.router(), state).merge(public))
}

async fn connect(
    State(claims): State<Claims>,
    Extension(state): Extension<Arc<ServerState>>,
    request: Request,
    next: Next,
) -> Response {
    if !matches!(
        request.uri().path(),
        AUTHORIZE_FLOW_PATH | AUTHORIZE_COMPLETE_PATH
    ) {
        return next.run(request).await;
    }
    // B7971 borrows its registry across admission, which must be free to read the live registry again.
    let mcp = McpState::shared(&state);
    let servers = snapshot(&mcp.core.registry).await;
    let registry = Arc::new(RwLock::new(servers));
    let failure = Arc::default();
    let access = Reachability {
        flows: mcp.oauth.flows.clone(),
        failure: Arc::clone(&failure),
    };
    let scoped = browser(&mcp, &state, registry, claims, access);
    let Ok(reply) = scoped.oneshot(request).await;
    match failure.get() {
        Some(error) => {
            let detail = error.detail.clone();
            (error.status, Json(DetailBody { detail })).into_response()
        }
        None => reply,
    }
}

fn browser(
    mcp: &McpState,
    state: &ServerState,
    registry: SharedRegistry,
    claims: Claims,
    reachability: Reachability,
) -> Router {
    let oauth = &mcp.oauth;
    let flows = &oauth.flows;
    let allowlists = &oauth.redirect_allowlists;
    OauthBrowser {
        registry,
        seal_cipher: Arc::clone(&flows.0.cipher),
        flows: flows.clone(),
        cipher: fresh_cipher(&state.config.general_settings.cipher),
        tokens: Arc::clone(&oauth.tokens),
        consent_page: Arc::clone(&oauth.consent_page),
        guard: SingleUseGuard::from(ClaimAuthority::Shared(claims)),
        consent_teams: flows.0.auth.users.clone(),
        reachability,
        sessions: flows.clone(),
        redirects: Redirects {
            base: Arc::clone(&oauth.base),
            allowlists: Arc::clone(allowlists),
        },
        credentials: flows.clone(),
        clock: Arc::clone(&flows.0.auth.clock),
        trusted_network: state.trusted_network.settings.as_ref().clone(),
        token_exchange_available: oauth.token_exchange_available,
        native_callbacks: allowlists.native_callbacks.clone(),
        token_expiry_buffer_seconds: TOKEN_EXPIRY_BUFFER_SECONDS,
    }
    .routes()
}
