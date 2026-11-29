use std::sync::Arc;

use axum::Router;
use axum::routing::{get, post};
use betterlite_mcp::gateway_dcr::ports::{LookupConsentTeams, LookupServerReachability};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;

use super::ports::{CredentialRead, RedirectTrust, SessionReader};
use super::{
    AUTHORIZE_COMPLETE_PATH, AUTHORIZE_FLOW_PATH, AUTHORIZE_MCP_SESSION_PATH, AUTHORIZE_PATH,
    CALLBACK_PATH, CLI_AUTH_PATH, OauthBrowser, REGISTER_PATH, SERVER_AUTHORIZE_PATH,
    SERVER_REGISTER_PATH, authorize, callback, cli_auth_endpoint, connect, register,
};
use crate::mcp::oauth_routes::ports::OauthFlows;

// the nine browser routes, one per line so the handler's seven type parameters stay readable
#[rustfmt::skip]
impl<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials> OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>
where
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
{
    pub fn routes(self) -> Router {
        Router::new()
            .route(CALLBACK_PATH, get(callback::callback_endpoint::<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>))
            .route(AUTHORIZE_MCP_SESSION_PATH, get(authorize::mcp_session_endpoint::<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>))
            .route(AUTHORIZE_PATH, get(authorize::authorize_endpoint::<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>))
            .route(SERVER_AUTHORIZE_PATH, get(authorize::authorize_endpoint::<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>))
            .route(REGISTER_PATH, post(register::register_endpoint::<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>))
            .route(SERVER_REGISTER_PATH, post(register::register_endpoint::<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>))
            .route(AUTHORIZE_FLOW_PATH, get(connect::describe_endpoint::<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>))
            .route(AUTHORIZE_COMPLETE_PATH, post(connect::complete_endpoint::<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>))
            .route(CLI_AUTH_PATH, get(cli_auth_endpoint::<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>))
            .with_state(Arc::new(self))
    }
}
