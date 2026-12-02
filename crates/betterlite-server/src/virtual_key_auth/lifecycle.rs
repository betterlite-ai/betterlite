use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, Uri, request::Parts};
use betterlite_auth::agent_policy::caller::{
    AgentCaller, CALLER_TEAM_ID_HEADER, CALLER_USER_ID_HEADER,
};
use betterlite_auth::auth_admission::principal::{PrincipalRequest, resolve_request_principal};
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::auth::auth_admission::rule::AuthAdmissionRule;
use crate::auth::auth_common_checks::rule::CommonChecksRule;
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;

use super::ports::ProjectionError;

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
    match value {
        "" => None,
        text => Some(text.to_owned()),
    }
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
    match principal(state, request.uri(), request.headers(), auth) {
        Ok(context) => Some(context),
        Err(error) => {
            tracing::warn!(error = %error, "Principal projection at auth seam failed (non-fatal)");
            None
        }
    }
}

// The internal-job adapter propagates a projection failure instead of warning.
pub(crate) fn principal(
    state: &ServerState,
    uri: &Uri,
    headers: &HeaderMap,
    auth: &UserAPIKeyAuth,
) -> Result<AuthContext, ProjectionError> {
    let request = principal_request(state, uri, headers);
    state.virtual_key_auth.principal.project(&request, auth)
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

pub(crate) fn restore(request: &mut Request<Body>, body: Option<Bytes>) {
    if let Some(bytes) = body {
        *request.body_mut() = Body::from(bytes);
    }
}

// The admission stage replaces the object the request proceeds with when the exception handler recovered it.
pub(crate) fn recovered(request: &Request<Body>) -> Option<UserAPIKeyAuth> {
    let rule = request.extensions().get::<Arc<AuthAdmissionRule>>()?;
    if !rule.recovered.load(Ordering::Acquire) {
        return None;
    }
    rule.applied
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

// common_checks mutates its own copy, so the object the seams read is the one it last wrote.
pub(crate) fn final_token(request: &Request<Body>, fallback: UserAPIKeyAuth) -> UserAPIKeyAuth {
    let Some(rule) = request.extensions().get::<Arc<CommonChecksRule>>() else {
        return fallback;
    };
    rule.tenant
        .applied
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap_or(fallback)
}

pub(crate) fn seal_and_route(
    state: &ServerState,
    token: &mut UserAPIKeyAuth,
    route: &str,
    body: &JsonObject,
) {
    let model = match body.get("model") {
        Some(Json::Text(model)) => Some(model.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    state.virtual_key_auth.identity_seal.seal(token, model);
    let normalized = state.auth_errors.routes.as_ref().map_or_else(
        || route.to_owned(),
        |routes| routes.normalize_request_route(route),
    );
    *request_identity(token).route = Some(normalized);
}
