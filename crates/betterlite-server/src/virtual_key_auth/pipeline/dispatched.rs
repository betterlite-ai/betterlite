use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{Request, request::Parts};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use secrecy::SecretString;

use crate::auth::auth_admission::install::{AdmissionFacts, install_rule};
use crate::auth::auth_admission::{prefetched, stage_input};
use crate::auth::auth_errors::FailureContext;
use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::state::ServerState;
use crate::virtual_key_auth::{Denied, lifecycle, raw_authorization};

// an OAuth2 or JWT caller skips the stage loop, so its admission stage runs here with the rule installed
pub(super) async fn dispatched_request(
    state: &Arc<ServerState>,
    parts: Parts,
    bytes: Bytes,
    token: UserAPIKeyAuth,
    context: AuthContext,
    master: Option<&SecretString>,
    failure_response: fn(&StageFailure) -> Response,
) -> Result<Request<Body>, Denied> {
    let mut request = Request::from_parts(parts, Body::from(bytes.clone()));
    request.extensions_mut().insert(Arc::clone(state));
    request.extensions_mut().insert(context.clone());
    request.extensions_mut().insert(token.clone());
    if let Err(failure) = admit(&mut request, &token, &context, &bytes, master).await {
        return Err(denied_request(&request, &bytes, failure, failure_response).await);
    }
    if let Some(applied) = lifecycle::recovered(&request) {
        request.extensions_mut().insert(applied);
    } else {
        request
            .extensions_mut()
            .insert(lifecycle::final_token(&request, token));
    }
    request.extensions_mut().insert(context);
    Ok(request)
}

// the AuthAdmission stage over the rule install_rule left in the extensions
async fn admit(
    request: &mut Request<Body>,
    token: &UserAPIKeyAuth,
    context: &AuthContext,
    bytes: &Bytes,
    master: Option<&SecretString>,
) -> Result<(), StageFailure> {
    install_rule(
        request,
        AdmissionFacts {
            token,
            context,
            bytes,
            master,
            force_virtual_key_checks: false,
            api_key: raw_authorization(request),
            cli_model: None,
        },
    )
    .await?;
    let staged = stage_input(request, Some(context), Some(bytes))?;
    let StageInput::AuthAdmission(admission) = staged else {
        return Err(StageFailure::Unhandled);
    };
    prefetched(admission).await.map(|_staged| ())
}

pub(super) async fn denied_request(
    request: &Request<Body>,
    bytes: &Bytes,
    failure: StageFailure,
    failure_response: fn(&StageFailure) -> Response,
) -> Denied {
    let context = FailureContext::of(request, Some(bytes));
    let response = context.respond(&failure, failure_response).await;
    Denied {
        response: Box::new(response),
        failure: Some(Box::new(failure)),
    }
}
