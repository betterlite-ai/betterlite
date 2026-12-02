use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{Request, request::Parts};
use axum::response::Response;
use betterlite_auth::auth_admission::destinations::seed_request_destinations;
use betterlite_auth::auth_errors::request_state::{DeferredBody, record_unparsable_body_failure};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use secrecy::SecretString;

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

pub(super) struct Finish {
    pub(super) state: Arc<ServerState>,
    pub(super) parts: Parts,
    pub(super) bytes: Bytes,
    pub(super) parsed: DeferredBody,
    pub(super) token: UserAPIKeyAuth,
    pub(super) context: Option<AuthContext>,
    pub(super) presented: Option<SecretString>,
    pub(super) route: String,
    pub(super) received: Received,
    pub(super) master: Option<SecretString>,
    pub(super) failure_response: fn(&StageFailure) -> Response,
}

pub(super) async fn finish(answer: Finish) -> Result<Request<Body>, Denied> {
    let Finish {
        state,
        parts,
        bytes,
        parsed,
        mut token,
        context: dispatched,
        presented,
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
        lifecycle::seal_and_route(&state, &mut token, &route, &parsed.body);
        record_unparsable_body_failure(
            &ServerPorts {
                hook: state.auth_errors.hook(),
            },
            &token,
            exception,
            &route,
        )
        .await;
        return Err(Denied {
            response: denial_response(exception),
            failure: None,
        });
    }
    // an OAuth backend answered before the credential gate; the request keeps the answer this server gives it today
    if let Some(context) = dispatched {
        let mut request = Request::from_parts(parts, Body::from(bytes));
        request.extensions_mut().insert(context);
        request.extensions_mut().insert(token);
        return Ok(request);
    }
    let context = lifecycle::context(&state, &parts, &token);
    let mut request = Request::from_parts(parts, Body::from(bytes));
    if let Some(configured) = &master {
        request
            .extensions_mut()
            .insert(ConfiguredMasterKey(configured.clone()));
    }
    request.extensions_mut().insert(SharedViews::default());
    request
        .extensions_mut()
        .insert(PipelineCredential(presented));
    request.extensions_mut().insert(PreAuthenticated(context));
    let (mut staged, authenticated, body) =
        run_stages(&state, request, master.as_deref(), failure_response).await?;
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
    if let Some(handoff) = budget_admission_handoff::run(&staged, rewritten.as_ref())
        && let Err(failure) = handoff.execute().await
    {
        let failure_context = FailureContext::of(&staged, rewritten.as_ref());
        let response = failure_context.respond(&failure, failure_response).await;
        return Err(Denied {
            response,
            failure: Some(failure),
        });
    }
    token = lifecycle::final_token(&staged, token);
    lifecycle::seal_and_route(&state, &mut token, &route, &parsed.body);
    let principal = lifecycle::project_or_warn(&state, &staged, &token);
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
    // a caller who sent both a bad key and a bad body gets the body's 400, after the auth diagnostics ran
    let answered = parsed
        .parse_failure
        .as_ref()
        .map_or(response, denial_response);
    Denied {
        response: answered,
        failure: Some(failure),
    }
}

pub(super) fn buffer_denied(error: BufferError, limit: usize) -> Denied {
    let response = match error {
        BufferError::TooLarge { observed } => body_too_large_response(observed, limit),
        BufferError::Unreadable(_) => unreadable_body_response(),
    };
    Denied {
        response,
        failure: None,
    }
}

async fn run_stages(
    state: &Arc<ServerState>,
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
                response: *response,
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
            response: *response,
            failure: None,
        }),
    }
}
