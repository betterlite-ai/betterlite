use super::Denied;
use super::intake::Received;
use super::lifecycle;
use crate::auth::auth_context_sources::PreAuthenticated;
use crate::auth::auth_context_sources::rewrite;
use crate::auth::auth_errors::{FailureContext, ServerPorts};
use crate::auth::auth_identity::{AuthContext, PipelineCredential, StageFailure};
use crate::auth::auth_key_lookup::ConfiguredMasterKey;
use crate::auth::auth_model_budgets::SharedViews;
use crate::auth::auth_resource_grants::denial_response;
use crate::auth::body_buffering::BufferError;
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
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
use std::sync::Arc;
pub(super) struct Finish {
    pub(super) state: Arc<ServerState>,
    pub(super) parts: Parts,
    pub(super) bytes: Bytes,
    pub(super) parsed: DeferredBody,
    pub(super) token: UserAPIKeyAuth,
    pub(super) context: Option<AuthContext>,
    pub(super) route: String,
    pub(super) received: Received,
    pub(super) master: Option<SecretString>,
    pub(super) failure_response: fn(&StageFailure) -> Response,
}
struct FinalizedStages {
    staged: Request<Body>,
    authenticated: Option<AuthContext>,
    rewritten: Option<Bytes>,
    token: UserAPIKeyAuth,
    route: String,
    parsed: DeferredBody,
    received: Received,
}
pub(super) async fn finish(answer: Finish) -> Result<Request<Body>, Denied> {
    let Finish {
        state,
        parts,
        bytes,
        parsed,
        mut token,
        context: dispatched,
        route,
        received,
        master,
        failure_response,
    } = answer;
    let scope = state.virtual_key_auth.scopes.enter();
    lifecycle::prepare(&mut token, &parts.headers);
    seed_request_destinations(
        state.auth_admission.destinations.as_deref(),
        &token,
        Some(&parts.headers),
    );
    if let Some(exception) = parsed.parse_failure.as_ref() {
        drop(scope);
        return Err(
            reject_parse_failure(&state, &mut token, &route, &parsed.body, exception).await,
        );
    }
    if let Some(context) = dispatched {
        return Ok(dispatched_request(parts, bytes, token, context));
    }
    finish_stages(
        Finish {
            state: Arc::clone(&state),
            parts,
            bytes,
            parsed,
            token,
            context: None,
            route,
            received,
            master,
            failure_response,
        },
        scope,
    )
    .await
}

fn dispatched_request(
    parts: Parts,
    bytes: Bytes,
    token: UserAPIKeyAuth,
    context: AuthContext,
) -> Request<Body> {
    let mut request = Request::from_parts(parts, Body::from(bytes));
    request.extensions_mut().insert(context);
    request.extensions_mut().insert(token);
    request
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
        route,
        received,
        master,
        failure_response,
        ..
    } = answer;
    let request = staged_request(&state, parts, bytes, &token, master.as_ref());
    let (mut staged, authenticated, body) =
        Box::pin(run_stages(request, master.as_ref(), failure_response)).await?;
    let rewritten = rewritten_body(&mut staged, body);
    if let Some(applied) = lifecycle::recovered(&staged) {
        staged.extensions_mut().insert(applied);
        if let Some(identity) = authenticated {
            staged.extensions_mut().insert(identity);
        }
        lifecycle::restore(&mut staged, rewritten);
        return Ok(staged);
    }
    drop(scope);
    finalize_stages(
        &state,
        FinalizedStages {
            staged,
            authenticated,
            rewritten,
            token,
            route,
            parsed,
            received,
        },
        failure_response,
    )
    .await
}

fn staged_request(
    state: &ServerState,
    parts: Parts,
    bytes: Bytes,
    token: &UserAPIKeyAuth,
    master: Option<&SecretString>,
) -> Request<Body> {
    let context = lifecycle::context(state, &parts, token);
    let mut request = Request::from_parts(parts, Body::from(bytes));
    if let Some(configured) = master {
        request
            .extensions_mut()
            .insert(ConfiguredMasterKey(configured.clone()));
    }
    request.extensions_mut().insert(SharedViews::default());
    request.extensions_mut().insert(PipelineCredential);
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
        rewritten,
        mut token,
        route,
        parsed,
        received,
    } = output;
    run_budget_handoff(&staged, rewritten.as_ref(), failure_response).await?;
    token = lifecycle::final_token(&staged, token);
    lifecycle::seal_and_route(state, &mut token, &route, &parsed.body);
    let principal = lifecycle::project_or_warn(state, &staged, &token);
    staged.extensions_mut().remove::<AuthContext>();
    if let Some(identity) = authenticated {
        staged.extensions_mut().insert(identity);
    }
    staged.extensions_mut().insert(token);
    if let Some(projected) = principal {
        staged.extensions_mut().insert(projected);
    }
    staged.extensions_mut().insert(received);
    lifecycle::restore(&mut staged, rewritten);
    Ok(staged)
}

async fn run_budget_handoff(
    staged: &Request<Body>,
    rewritten: Option<&Bytes>,
    failure_response: fn(&StageFailure) -> Response,
) -> Result<(), Denied> {
    let Some(handoff) = budget_admission_handoff::run(staged, rewritten) else {
        return Ok(());
    };
    if let Err(failure) = handoff.execute().await {
        let failure_context = FailureContext::of(staged, rewritten);
        let response = failure_context.respond(&failure, failure_response).await;
        return Err(Denied {
            response: Box::new(response),
            failure: Some(Box::new(failure)),
        });
    }
    Ok(())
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
) -> Result<(Request<Body>, Option<AuthContext>, Option<Bytes>), Denied> {
    let placeholder = SecretString::from(String::new());
    let secret = master.unwrap_or(&placeholder);
    let prepared = match rewrite::prepare(request, secret, failure_response).await {
        Ok(prepared) => prepared,
        Err(response) => {
            return Err(Denied {
                response,
                failure: None,
            });
        }
    };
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
