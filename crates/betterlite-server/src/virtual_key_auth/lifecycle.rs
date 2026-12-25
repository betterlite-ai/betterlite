use crate::auth::auth_admission::install::{AdmissionFacts, install_rule};
use crate::auth::auth_admission::rule::AuthAdmissionRule;
use crate::auth::auth_admission::{prefetched, stage_input};
use crate::auth::auth_common_checks::rule::CommonChecksRule;
use crate::auth::auth_context_sources::PreAuthenticated;
use crate::auth::auth_errors::FailureContext;
use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::master_database_auth;
use crate::state::ServerState;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, Uri, header, request::Parts};
use axum::response::Response;
use betterlite_auth::agent_policy::caller::{
    AgentCaller, CALLER_TEAM_ID_HEADER, CALLER_USER_ID_HEADER,
};
use betterlite_auth::auth_admission::principal::{PrincipalRequest, resolve_request_principal};
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use opentelemetry::Context;
use secrecy::SecretString;
use std::mem;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use super::Denied;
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
    if let Some(master) = master_database_auth::master_context(auth) {
        return master;
    }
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
    let principal_request = principal_request(state, request.uri(), request.headers());
    match state
        .virtual_key_auth
        .principal
        .project(&principal_request, auth)
    {
        Ok(context) => Some(context),
        Err(error) => {
            tracing::warn!(error = %error, "Principal projection at auth seam failed (non-fatal)");
            None
        }
    }
}
fn principal_request<'request>(
    state: &'request ServerState,
    uri: &'request Uri,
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
// the admission's stamped token first, then common checks' own, so the handler sees the end user and reservation
pub(crate) fn final_token(request: &Request<Body>, fallback: UserAPIKeyAuth) -> UserAPIKeyAuth {
    let admitted = request
        .extensions()
        .get::<Arc<AuthAdmissionRule>>()
        .and_then(|rule| {
            rule.applied
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        });
    if let Some(applied) = admitted {
        return applied;
    }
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
) -> Option<Context> {
    let model = match body.get("model") {
        Some(Json::Text(model)) => Some(model.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    let seeded = state.virtual_key_auth.identity_seal.seal(token, model);
    let normalized = state.auth_errors.routes.as_ref().map_or_else(
        || route.to_owned(),
        |routes| routes.normalize_request_route(route),
    );
    *request_identity(token).route = Some(normalized);
    seeded
}

// LiteLLM's api_key_header: the raw Authorization text, empty when the caller sent none
pub(super) fn raw_authorization(request: &Request<Body>) -> SecretString {
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    SecretString::from(authorization.to_owned())
}

// an OAuth2 or JWT caller skips the stage loop, so its admission stage runs here with the rule installed
pub(super) struct DispatchedCall {
    pub(super) state: Arc<ServerState>,
    pub(super) parts: Parts,
    pub(super) bytes: Bytes,
    pub(super) token: UserAPIKeyAuth,
    pub(super) context: AuthContext,
    pub(super) master: Option<SecretString>,
    pub(super) failure_response: fn(&StageFailure) -> Response,
}

pub(super) async fn dispatched_request(call: DispatchedCall) -> Result<Request<Body>, Denied> {
    let DispatchedCall {
        state,
        parts,
        bytes,
        token,
        context,
        master,
        failure_response,
    } = call;
    let mut request = Request::from_parts(parts, Body::from(bytes.clone()));
    request.extensions_mut().insert(Arc::clone(&state));
    request.extensions_mut().insert(context.clone());
    request.extensions_mut().insert(token.clone());
    if let Err(failure) = admit(&mut request, &token, &context, &bytes, master.as_ref()).await {
        return Err(denied_request(request, &bytes, failure, failure_response).await);
    }
    if let Some(applied) = recovered(&request) {
        request.extensions_mut().insert(applied);
    } else {
        let admitted = final_token(&request, token);
        request.extensions_mut().insert(admitted);
    }
    request.extensions_mut().insert(context);
    Ok(request)
}

async fn admit(
    request: &mut Request<Body>,
    token: &UserAPIKeyAuth,
    context: &AuthContext,
    bytes: &Bytes,
    master: Option<&SecretString>,
) -> Result<(), StageFailure> {
    // install_rule reads the server from the request as well, and admits nothing without it
    let cli_model = request
        .extensions()
        .get::<Arc<ServerState>>()
        .and_then(|state| state.shared.cli.user_model.clone());
    install_rule(
        request,
        AdmissionFacts {
            token,
            context,
            bytes,
            master,
            force_virtual_key_checks: false,
            stage_loop: false,
            api_key: raw_authorization(request),
            cli_model,
        },
    )
    .await?;
    let staged = stage_input(request, Some(context), Some(bytes))?;
    let StageInput::AuthAdmission(admission) = staged else {
        return Err(StageFailure::Unhandled);
    };
    prefetched(admission).await.map(|_staged| ())
}

pub(super) async fn install_admission(
    request: &mut Request<Body>,
    master: Option<&SecretString>,
    token: &UserAPIKeyAuth,
    bytes: &Bytes,
    failure_response: fn(&StageFailure) -> Response,
) -> Result<(), Denied> {
    let Some(context) = request
        .extensions()
        .get::<PreAuthenticated>()
        .map(|authenticated| authenticated.0.clone())
    else {
        return Ok(());
    };
    let cli_model = request
        .extensions()
        .get::<Arc<ServerState>>()
        .and_then(|state| state.shared.cli.user_model.clone());
    let facts = AdmissionFacts {
        token,
        context: &context,
        bytes,
        master,
        force_virtual_key_checks: false,
        stage_loop: true,
        api_key: raw_authorization(request),
        cli_model,
    };
    if let Err(failure) = install_rule(request, facts).await {
        let owned = mem::replace(request, Request::new(Body::empty()));
        return Err(denied_request(owned, bytes, failure, failure_response).await);
    }
    Ok(())
}

pub(super) async fn denied_request(
    request: Request<Body>,
    bytes: &Bytes,
    failure: StageFailure,
    failure_response: fn(&StageFailure) -> Response,
) -> Denied {
    let context = FailureContext::of(&request, Some(bytes));
    let response = context.respond(&failure, failure_response).await;
    Denied {
        response: Box::new(response),
        failure: Some(Box::new(failure)),
    }
}
