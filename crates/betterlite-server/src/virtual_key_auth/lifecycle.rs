use axum::body::Body;
use axum::http::{HeaderMap, Request, Uri, request::Parts};
use betterlite_auth::agent_policy::caller::{
    AgentCaller, CALLER_TEAM_ID_HEADER, CALLER_USER_ID_HEADER,
};
use betterlite_auth::auth_admission::principal::{PrincipalRequest, resolve_request_principal};
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;

// budget_reservation starts null on every request, and the caller headers only narrow an agent key's access.
pub(crate) fn prepare(auth: &mut UserAPIKeyAuth, headers: &HeaderMap) {
    let fields = request_identity(auth);
    *fields.reservation = None;
    *fields.caller = agent_caller(fields.agent_id, headers);
}

// agent_caller_from_headers: only a truthy agent_id enables the first case-insensitive lookup, and an empty value is absent.
pub(crate) fn agent_caller(agent: Option<&str>, headers: &HeaderMap) -> Option<AgentCaller> {
    agent.filter(|id| !id.is_empty())?;
    let user_id = header(headers, CALLER_USER_ID_HEADER);
    let team_id = header(headers, CALLER_TEAM_ID_HEADER);
    if user_id.is_none() && team_id.is_none() {
        return None;
    }
    Some(AgentCaller { user_id, team_id })
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    let value = headers.get(name)?.to_str().ok()?.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

// The identity the authorization stages read, projected off the key the builder already fetched.
pub(crate) fn context(state: &ServerState, parts: &Parts, auth: &UserAPIKeyAuth) -> AuthContext {
    let request = principal_request(state, &parts.uri, &parts.headers);
    AuthContext {
        principal: resolve_request_principal(&request, auth),
    }
}

// The seam projection: one call on the key the builder fetched, and a failure never rejects the request.
pub(crate) fn project_or_warn(
    state: &ServerState,
    request: &Request<Body>,
    auth: &UserAPIKeyAuth,
) -> Option<AuthContext> {
    let principal = principal_request(state, request.uri(), request.headers());
    match state.virtual_key_auth.principal.project(&principal, auth) {
        Ok(context) => Some(context),
        Err(error) => {
            tracing::warn!(error = %error, "Principal projection at auth seam failed (non-fatal)");
            None
        }
    }
}

// The connection layer keeps the peer address to itself, so the request headers are the only client source.
fn principal_request<'request>(
    state: &ServerState,
    uri: &Uri,
    headers: &'request HeaderMap,
) -> PrincipalRequest<'request> {
    PrincipalRequest {
        peer: None,
        scheme: uri.scheme_str().unwrap_or("http"),
        headers,
        trusted_proxy_ranges: state.trusted_network.settings.trusted_proxy_ranges.as_ref(),
    }
}
