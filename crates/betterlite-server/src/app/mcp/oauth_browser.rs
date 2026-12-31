mod ports;
mod tests;

use std::sync::Arc;

use axum::{Extension, Router, middleware::from_fn_with_state};
use betterlite_db::oauth_token_resolution::TOKEN_EXPIRY_BUFFER_SECONDS;
use betterlite_mcp::gateway_dcr::single_use::SingleUseGuard;
use betterlite_server_mcp::mcp::{
    oauth_browser::OauthBrowser, oauth_routes::OauthRoutes, oauth_sessions::route::SessionRoute,
};

use self::ports::{Redirects, TemporaryServers};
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
    let public = browser(mcp, state)
        .merge(management.router())
        .route_layer(context)
        .route_layer(Extension(Arc::clone(state)));
    // Only session creation needs the key layer. Browser navigation can authenticate by cookie.
    with_request_timeout(with_key_auth(session.router(), state).merge(public))
}

fn browser(mcp: &McpState, state: &ServerState) -> Router {
    let oauth = &mcp.oauth;
    let flows = &oauth.flows;
    let allowlists = &oauth.redirect_allowlists;
    OauthBrowser {
        registry: Arc::clone(&mcp.core.registry.servers),
        seal_cipher: Arc::clone(&flows.0.cipher),
        flows: flows.clone(),
        cipher: fresh_cipher(&state.config.general_settings.cipher),
        tokens: Arc::clone(&oauth.tokens),
        consent_page: Arc::clone(&oauth.consent_page),
        guard: SingleUseGuard::from(claim_authority(oauth.redis.as_ref())),
        consent_teams: flows.0.auth.users.clone(),
        reachability: flows.clone(),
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
