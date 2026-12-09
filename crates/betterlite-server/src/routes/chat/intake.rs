use std::sync::Arc;

use axum::response::Response;
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;

use crate::api::request_intake::{IntakeCaller, IntakeFailure};
use crate::api::request_setup;
use crate::route_read_through::route_with_read_through;
use crate::routing::simple_shuffle::pick_deployment;
use crate::server::render::{FailureShape, plain_failure};
use crate::state::ServerState;

use super::{CallContext, ChatRouteState};

// intake runs only where the auth stage put a caller on the request; a route test without one stays bare
pub(super) fn intake_for(
    caller: &IntakeCaller,
    request: ChatRequest,
    body: &[u8],
) -> Result<(ChatRequest, Option<RequestIntakeResult>), IntakeFailure> {
    let (Some(server), Some(_auth)) = (caller.server.as_deref(), caller.auth.as_ref()) else {
        return Ok((request, None));
    };
    let outcome = request_setup::prepare(server, caller, &request, body)?;
    Ok((outcome.request, Some(outcome.result)))
}

pub(super) fn intake_failure(failure: &IntakeFailure, call: &CallContext<'_>) -> Response {
    let message = if failure.status.is_server_error() {
        call.errors
            .redactor
            .redact_internal_details(&failure.message)
    } else {
        failure.message.clone()
    };
    tracing::warn!(error = %message, "chat request failed during intake");
    plain_failure(
        call,
        None,
        FailureShape {
            status: failure.status,
            error_type: failure.error_type,
            param: failure.param.clone(),
            message,
            repeat_message: false,
        },
    )
}

pub(super) async fn routed_deployment(
    state: &ChatRouteState,
    model: Option<&str>,
    server: Option<Arc<ServerState>>,
) -> Result<ChatDeployment, ProxyModelNotFoundError> {
    let model_text = model.map(str::to_owned);
    let read_through =
        server.and_then(|server_state| server_state.model_read_through.read_through.clone());
    let executor = Arc::clone(&state.executor);
    // the AsyncFn bound cannot prove Send for a captured reference, so the attempt owns its reads
    let attempt = move || {
        let shared_executor = Arc::clone(&executor);
        let shared_model = model_text.clone();
        async move {
            let text = shared_model.as_deref().unwrap_or("None");
            let route = route_endpoint("acompletion").unwrap_or("acompletion");
            let deployment = pick_deployment(&shared_executor, text)
                .map_err(|_error| ProxyModelNotFoundError::new(route, text, true))?;
            Ok(deployment.clone())
        }
    };
    route_with_read_through(model, read_through.as_deref(), attempt).await
}
