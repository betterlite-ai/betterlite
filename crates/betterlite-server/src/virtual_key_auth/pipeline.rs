use super::{Denied, intake::Received, lifecycle};
use crate::auth::auth_admission::install::{AdmissionFacts, install_rule};
use crate::auth::auth_context_sources::{PreAuthenticated, rewrite};
use crate::auth::auth_errors::{FailureContext, ServerPorts};
use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::auth_resource_grants::denial_response;
use crate::auth::body_buffering::BufferError;
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::auth::{auth_key_lookup::ConfiguredMasterKey, auth_model_budgets::SharedViews};
use crate::auth::{auth_stage_loop, budget_admission_handoff, rewritten_body};
use crate::state::ServerState;
use axum::body::{Body, Bytes};
use axum::http::{Request, request::Parts};
use axum::response::Response;
use betterlite_auth::auth_admission::destinations::seed_request_destinations;
use betterlite_auth::auth_errors::request_state::{DeferredBody, record_unparsable_body_failure};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;
use std::mem;
use std::sync::Arc;

use super::lifecycle::{DispatchedCall, denied_request, dispatched_request};

pub(super) struct Finish {
    pub(super) state: Arc<ServerState>,
    pub(super) parts: Parts,
    pub(super) bytes: Bytes,
    pub(super) parsed: DeferredBody,
    pub(super) token: UserAPIKeyAuth,
    pub(super) context: Option<AuthContext>,
    pub(super) project_principal: bool,
    pub(super) route: String,
    pub(super) received: Received,
    pub(super) master: Option<SecretString>,
    pub(super) failure_response: fn(&StageFailure) -> Response,
}
struct FinalizedStages {
    staged: Request<Body>,
    authenticated: Option<AuthContext>,
    project_principal: bool,
    rewritten: Option<Bytes>,
    token: UserAPIKeyAuth,
    route: String,
    parsed: DeferredBody,
    received: Received,
}
pub(super) async fn finish(
    mut answer: Finish,
    scope: Box<dyn Send + '_>,
) -> Result<Request<Body>, Denied> {
    lifecycle::prepare(&mut answer.token, &answer.parts.headers);
    seed_request_destinations(
        answer.state.auth_admission.destinations.as_deref(),
        &answer.token,
        Some(&answer.parts.headers),
    );
    if let Some(exception) = answer.parsed.parse_failure.as_ref() {
        drop(scope);
        return Err(reject_parse_failure(
            &answer.state,
            &mut answer.token,
            &answer.route,
            &answer.parsed.body,
            exception,
        )
        .await);
    }
    if let Some(context) = answer.context.take() {
        return Box::pin(dispatched_request(DispatchedCall {
            state: answer.state,
            parts: answer.parts,
            bytes: answer.bytes,
            token: answer.token,
            context,
            master: answer.master,
            failure_response: answer.failure_response,
        }))
        .await;
    }
    Box::pin(finish_stages(answer, scope)).await
}

async fn reject_parse_failure(
    state: &Arc<ServerState>,
    token: &mut UserAPIKeyAuth,
    route: &str,
    body: &JsonObject,
    exception: &ProxyException,
) -> Denied {
    lifecycle::seal_and_route(state, token, route, body);
    record_unparsable_body_failure(
        &ServerPorts {
            hook: state.auth_errors.hook(),
        },
        token,
        exception,
        route,
    )
    .await;
    Denied {
        response: Box::new(denial_response(exception)),
        failure: None,
    }
}

async fn finish_stages(answer: Finish, scope: Box<dyn Send + '_>) -> Result<Request<Body>, Denied> {
    let Finish {
        state,
        parts,
        bytes,
        parsed,
        token,
        project_principal,
        route,
        received,
        master,
        failure_response,
        ..
    } = answer;
    let request = staged_request(&state, parts, bytes.clone(), &token, master.as_ref());
    let (mut staged, authenticated, body) = Box::pin(run_stages(
        request,
        master.as_ref(),
        failure_response,
        &token,
        &bytes,
    ))
    .await?;
    let rewritten = rewritten_body(&mut staged, body);
    if let Some(applied) = lifecycle::recovered(&staged) {
        return Ok(recovered_staged(staged, applied, authenticated, rewritten));
    }
    drop(scope);
    let output = FinalizedStages {
        staged,
        authenticated,
        project_principal,
        rewritten,
        token,
        route,
        parsed,
        received,
    };
    Box::pin(finalize_stages(&state, output, failure_response)).await
}

// B757's recovery: the token it answered with, the identity it recovered and the body rewrite all reach the handler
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
    output: FinalizedStages,
    failure_response: fn(&StageFailure) -> Response,
) -> Result<Request<Body>, Denied> {
    let FinalizedStages {
        mut staged,
        authenticated,
        project_principal,
        rewritten,
        mut token,
        route,
        parsed,
        received,
    } = output;
    if let Some(handoff) = budget_admission_handoff::run(&staged, rewritten.as_ref())
        && let Err(failure) = handoff.execute().await
    {
        let context = FailureContext::of(&staged, rewritten.as_ref());
        let response = context.respond(&failure, failure_response).await;
        return Err(Denied {
            response: Box::new(response),
            failure: Some(Box::new(failure)),
        });
    }
    token = lifecycle::final_token(&staged, token);
    lifecycle::seal_and_route(state, &mut token, &route, &parsed.body);
    // the dev-mode identity authenticates nothing, so the handlers see no caller
    let principal = if project_principal {
        lifecycle::project_or_warn(state, &staged, &token)
    } else {
        None
    };
    staged.extensions_mut().remove::<AuthContext>();
    staged.extensions_mut().insert(token);
    if let Some(mut projected) = principal {
        projected.principal.end_user = authenticated.and_then(|auth| auth.principal.end_user);
        staged.extensions_mut().insert(projected);
    }
    staged.extensions_mut().insert(received);
    lifecycle::restore(&mut staged, rewritten);
    Ok(staged)
}

pub(super) async fn deny(
    parts: Parts,
    bytes: &Bytes,
    parsed: DeferredBody,
    failure: StageFailure,
    failure_response: fn(&StageFailure) -> Response,
) -> Denied {
    let request = Request::from_parts(parts, Body::empty());
    let context = FailureContext::of(&request, Some(bytes));
    let response = context.respond(&failure, failure_response).await;
    let answered = parsed
        .parse_failure
        .as_ref()
        .map_or(response, denial_response);
    Denied {
        response: Box::new(answered),
        failure: Some(Box::new(failure)),
    }
}
pub(super) fn buffer_denied(error: &BufferError, limit: usize) -> Denied {
    let response = match error {
        BufferError::TooLarge { observed } => body_too_large_response(*observed, limit),
        BufferError::Unreadable(_) => unreadable_body_response(),
    };
    Denied {
        response: Box::new(response),
        failure: None,
    }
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
    let mut prepared = match rewrite::prepare(request, secret, failure_response).await {
        Ok(prepared) => prepared,
        Err(response) => {
            return Err(Denied {
                response,
                failure: None,
            });
        }
    };
    // the admission rule goes in after prepare so the Markers it reads exist; the stage loop then runs it
    install_admission(&mut prepared, master, token, bytes, failure_response).await?;
    match Box::pin(auth_stage_loop::run_stages(
        prepared,
        secret,
        failure_response,
    ))
    .await
    {
        Ok(output) => Ok(output),
        Err(response) => Err(Denied {
            response,
            failure: None,
        }),
    }
}

// only a caller resolution that left a PreAuthenticated context gets the rule, which the dispatched branch installs itself
async fn install_admission(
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
    let facts = AdmissionFacts {
        token,
        context: &context,
        bytes,
        master,
        force_virtual_key_checks: false,
        stage_loop: true,
        api_key: lifecycle::raw_authorization(request),
        cli_model: None,
    };
    if let Err(failure) = install_rule(request, facts).await {
        let owned = mem::replace(request, Request::new(Body::empty()));
        return Err(denied_request(owned, bytes, failure, failure_response).await);
    }
    Ok(())
}
