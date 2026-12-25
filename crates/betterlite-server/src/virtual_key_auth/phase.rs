use std::future::Future;

use axum::body::{Body, Bytes};
use axum::http::Request;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::auth_errors::request_state::DeferredBody;
use betterlite_error::proxy_exception::ProxyException;
use opentelemetry::context::FutureExt as _;

use super::Denied;
use super::ports::AuthScope;
use crate::auth::auth_errors::{FailureContext, raised_exception};
use crate::auth::auth_identity::StageFailure;
use crate::error_body::denial_response;

// what a builder rejection leaves behind for its answer
pub(super) struct Rejected {
    pub(super) parts: Parts,
    pub(super) parsed: DeferredBody,
    pub(super) failure: StageFailure,
}

// the builder's exception handler runs inside the auth phase, and the exception that leaves it stamps the phase
pub(super) async fn deny(
    rejected: Rejected,
    bytes: &Bytes,
    scope: &dyn AuthScope,
    failure_response: fn(&StageFailure) -> Response,
) -> Denied {
    let Rejected {
        parts,
        parsed,
        failure,
    } = rejected;
    // a body that never parsed is re-raised inside the phase, so its exception is the one use_span records
    let raised = parsed
        .parse_failure
        .clone()
        .or_else(|| raised_exception(&failure));
    let request = Request::from_parts(parts, Body::empty());
    let context = FailureContext::of(&request, Some(bytes));
    let response = context
        .respond(&failure, failure_response)
        .with_context(scope.context())
        .await;
    let answered = parsed
        .parse_failure
        .as_ref()
        .map_or(response, denial_response);
    scope.fail(raised.as_ref(), answered.status());
    Denied {
        response: Box::new(answered),
        failure: Some(Box::new(failure)),
    }
}

// _authorize_authenticated_request runs inside the auth phase too, and a denial it answers stamps the phase
pub(super) async fn in_phase<Stages, Output>(
    scope: &dyn AuthScope,
    stages: Stages,
) -> Result<Output, Denied>
where
    Stages: Future<Output = Result<Output, Denied>> + Send,
    Output: Send,
{
    let outcome = stages.with_context(scope.context()).await;
    if let Err(denied) = &outcome {
        let raised = denied.failure.as_deref().and_then(phase_exception);
        scope.fail(raised.as_ref(), denied.response.status());
    }
    outcome
}

// an admission rejection holds the exception its own handler raised, and that one leaves the phase
fn phase_exception(failure: &StageFailure) -> Option<ProxyException> {
    if let StageFailure::AuthAdmission(exception) = failure {
        return Some((**exception).clone());
    }
    raised_exception(failure)
}
