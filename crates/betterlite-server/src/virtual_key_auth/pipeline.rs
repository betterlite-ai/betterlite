use super::builder::Resolved;
use super::phase::in_phase;
use super::ports::AuthScope;
use super::{Denied, SeededIdentity, intake::Received, lifecycle};
use crate::auth::auth_context_sources::{PreAuthenticated, rewrite};
use crate::auth::auth_errors::{FailureContext, ServerPorts};
use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::{auth_key_lookup::ConfiguredMasterKey, auth_model_budgets::SharedViews};
use crate::auth::{auth_stage_loop, budget_admission_handoff, rewritten_body};
use crate::error_body::denial_response;
use crate::state::ServerState;
use axum::body::{Body, Bytes};
use axum::http::{Request, request::Parts};
use axum::response::Response;
use betterlite_auth::auth_admission::destinations::seed_request_destinations;
use betterlite_auth::auth_errors::request_state::{DeferredBody, record_unparsable_body_failure};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use secrecy::SecretString;
use std::sync::Arc;

use super::lifecycle::{DispatchedCall, dispatched_request};

pub(super) struct Finish<'scope> {
    pub(super) state: Arc<ServerState>,
    pub(super) parts: Parts,
    pub(super) bytes: Bytes,
    pub(super) parsed: DeferredBody,
    pub(super) resolved: Resolved,
    pub(super) route: String,
    pub(super) received: Received,
    pub(super) master: Option<SecretString>,
    pub(super) failure_response: fn(&StageFailure) -> Response,
    // user_api_key_auth's phase_span and spend scope, left before the identity is sealed
    pub(super) scope: Box<dyn AuthScope + 'scope>,
}
struct FinalizedStages<'scope> {
    staged: Request<Body>,
    authenticated: Option<AuthContext>,
    project_principal: bool,
    rewritten: Option<Bytes>,
    token: UserAPIKeyAuth,
    route: String,
    parsed: DeferredBody,
    received: Received,
    // common_checks reserves the budget inside the auth phase, which closes before the identity is sealed
    scope: Box<dyn AuthScope + 'scope>,
}
pub(super) async fn finish(mut answer: Finish<'_>) -> Result<Request<Body>, Denied> {
    lifecycle::prepare(&mut answer.resolved.token, &answer.parts.headers);
    seed_request_destinations(
        answer.state.auth_admission.destinations.as_deref(),
        &answer.resolved.token,
        Some(&answer.parts.headers),
    );
    if let Some(exception) = answer.parsed.parse_failure.as_ref() {
        drop(answer.scope);
        return Err(reject_parse_failure(
            &answer.state,
            &mut answer.resolved.token,
            &answer.route,
            &answer.parsed.body,
            exception,
        )
        .await);
    }
    if let Some(context) = answer.resolved.context.take() {
        return Box::pin(finish_dispatched(answer, context)).await;
    }
    Box::pin(finish_stages(answer)).await
}

// LiteLLM authorizes every backend's caller inside the auth phase and seeds its identity once the phase closed
async fn finish_dispatched(
    answer: Finish<'_>,
    context: AuthContext,
) -> Result<Request<Body>, Denied> {
    let Finish {
        state,
        parts,
        bytes,
        parsed,
        resolved,
        route,
        received,
        master,
        failure_response,
        scope,
    } = answer;
    let call = DispatchedCall {
        state: Arc::clone(&state),
        parts,
        bytes,
        token: resolved.token,
        context,
        master,
        failure_response,
    };
    let mut admitted = Box::pin(in_phase(&*scope, dispatched_request(call))).await?;
    drop(scope);
    // a recovered identity is returned before seed_request_identity, as on the stage loop path
    if lifecycle::recovered(&admitted).is_some() {
        return Ok(admitted);
    }
    if let Some(mut token) = admitted.extensions_mut().remove::<UserAPIKeyAuth>() {
        if let Some(seeded) = lifecycle::seal_and_route(&state, &mut token, &route, &parsed.body) {
            admitted.extensions_mut().insert(SeededIdentity(seeded));
        }
        admitted.extensions_mut().insert(token);
    }
    admitted.extensions_mut().insert(received);
    Ok(admitted)
}

async fn reject_parse_failure(
    state: &Arc<ServerState>,
    token: &mut UserAPIKeyAuth,
    route: &str,
    body: &JsonObject,
    exception: &ProxyException,
) -> Denied {
    let seeded = lifecycle::seal_and_route(state, token, route, body);
    // the failure hook runs after seed_request_identity, under the baggage it attached
    record_unparsable_body_failure(
        &ServerPorts {
            hook: state.auth_errors.hook(),
        },
        token,
        exception,
        route,
    )
    .with_context(seeded.unwrap_or_else(Context::current))
    .await;
    Denied {
        response: Box::new(denial_response(exception)),
        failure: None,
    }
}

async fn finish_stages(answer: Finish<'_>) -> Result<Request<Body>, Denied> {
    let Finish {
        state,
        parts,
        bytes,
        parsed,
        resolved:
            Resolved {
                token,
                project_principal,
                ..
            },
        route,
        received,
        master,
        failure_response,
        scope,
    } = answer;
    let request = staged_request(&state, parts, bytes.clone(), &token, master.as_ref());
    let pending = run_stages(request, master.as_ref(), failure_response, &token, &bytes);
    let (mut staged, authenticated, body) = Box::pin(in_phase(&*scope, pending)).await?;
    let rewritten = rewritten_body(&mut staged, body);
    if let Some(applied) = lifecycle::recovered(&staged) {
        return Ok(recovered_staged(staged, applied, authenticated, rewritten));
    }
    let output = FinalizedStages {
        staged,
        authenticated,
        project_principal,
        rewritten,
        token,
        route,
        parsed,
        received,
        scope,
    };
    Box::pin(finalize_stages(&state, output, failure_response)).await
}

fn recovered_staged(
    mut staged: Request<Body>,
    applied: UserAPIKeyAuth,
    authenticated: Option<AuthContext>,
    rewritten: Option<Bytes>,
) -> Request<Body> {
    staged.extensions_mut().insert(applied);
    if let Some(identity) = authenticated {
        staged.extensions_mut().insert(identity);
    }
    lifecycle::restore(&mut staged, rewritten);
    staged
}

fn staged_request(
    state: &ServerState,
    parts: Parts,
    bytes: Bytes,
    token: &UserAPIKeyAuth,
    master: Option<&SecretString>,
) -> Request<Body> {
    let context = lifecycle::context(state, &parts, token);
    let credential = super::stages::credential(state, &parts, master);
    let mut request = Request::from_parts(parts, Body::from(bytes));
    if let Some(configured) = master {
        request
            .extensions_mut()
            .insert(ConfiguredMasterKey(configured.clone()));
    }
    request.extensions_mut().insert(SharedViews::default());
    request.extensions_mut().insert(credential);
    request.extensions_mut().insert(PreAuthenticated(context));
    request
}

async fn finalize_stages(
    state: &Arc<ServerState>,
    output: FinalizedStages<'_>,
    failure_response: fn(&StageFailure) -> Response,
) -> Result<Request<Body>, Denied> {
    let FinalizedStages {
        staged,
        authenticated,
        project_principal,
        rewritten,
        mut token,
        route,
        parsed,
        received,
        scope,
    } = output;
    let reserved = reserve_budget(staged, rewritten.as_ref(), failure_response);
    let mut admitted = Box::pin(in_phase(&*scope, reserved)).await?;
    drop(scope);
    token = lifecycle::final_token(&admitted, token);
    if let Some(seeded) = lifecycle::seal_and_route(state, &mut token, &route, &parsed.body) {
        admitted.extensions_mut().insert(SeededIdentity(seeded));
    }
    // the dev-mode identity authenticates nothing, so the handlers see no caller
    let principal = if project_principal {
        lifecycle::project_or_warn(state, &admitted, &token)
    } else {
        None
    };
    admitted.extensions_mut().remove::<AuthContext>();
    admitted.extensions_mut().insert(token);
    if let Some(mut projected) = principal {
        projected.principal.end_user = authenticated.and_then(|auth| auth.principal.end_user);
        admitted.extensions_mut().insert(projected);
    }
    admitted.extensions_mut().insert(received);
    lifecycle::restore(&mut admitted, rewritten);
    Ok(admitted)
}
async fn reserve_budget(
    staged: Request<Body>,
    rewritten: Option<&Bytes>,
    failure_response: fn(&StageFailure) -> Response,
) -> Result<Request<Body>, Denied> {
    if let Some(handoff) = budget_admission_handoff::run(&staged, rewritten)
        && let Err(failure) = handoff.execute().await
    {
        let context = FailureContext::of(&staged, rewritten);
        return Err(context.deny(failure, failure_response).await);
    }
    Ok(staged)
}
async fn run_stages(
    request: Request<Body>,
    master: Option<&SecretString>,
    failure_response: fn(&StageFailure) -> Response,
    token: &UserAPIKeyAuth,
    bytes: &Bytes,
) -> Result<(Request<Body>, Option<AuthContext>, Option<Bytes>), Denied> {
    let placeholder = SecretString::from(String::new());
    let secret = master.unwrap_or(&placeholder);
    let mut prepared = rewrite::prepare(request, secret, failure_response).await?;
    // the admission rule goes in after prepare so the Markers it reads exist; the stage loop then runs it
    lifecycle::install_admission(&mut prepared, master, token, bytes, failure_response).await?;
    Box::pin(auth_stage_loop::run_stages(
        prepared,
        secret,
        failure_response,
    ))
    .await
}
