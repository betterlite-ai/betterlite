use super::ports::ProjectionError;
use crate::auth::auth_admission::rule::AuthAdmissionRule;
use crate::auth::auth_common_checks::rule::CommonChecksRule;
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;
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
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;
pub(crate) fn prepare(auth: &mut UserAPIKeyAuth, headers: &HeaderMap) {
    let fields = request_identity(auth);
    *fields.reservation = None;
    *fields.caller = agent_caller(fields.agent_id, headers);
}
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
pub(crate) fn context(state: &ServerState, parts: &Parts, auth: &UserAPIKeyAuth) -> AuthContext {
    let request = principal_request(state, &parts.uri, &parts.headers);
    AuthContext {
        principal: resolve_request_principal(&request, auth),
    }
}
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
pub(crate) fn principal(
    state: &ServerState,
    uri: &Uri,
    headers: &HeaderMap,
    auth: &UserAPIKeyAuth,
) -> Result<AuthContext, ProjectionError> {
    let request = principal_request(state, uri, headers);
    state.virtual_key_auth.principal.project(&request, auth)
}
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
