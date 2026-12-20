use std::sync::Arc;

use axum::response::Response;
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_core::operation::chat::first_message::first_message_has_content;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;

use crate::api::request_intake::{IntakeCaller, IntakeFailure};
use crate::api::request_setup;
use crate::app::inference::chat_stream::stream_caller;
use crate::route_read_through::route_with_read_through;
use crate::routing::router_weights::{self, strip_untrusted_root_controls};
use crate::server::render::{FailureShape, plain_failure};

use super::{CallContext, ChatRouteState, PreparedChat};

// intake runs only where the auth stage put a caller on the request; a route test without one stays bare
pub(super) fn intake_for(
    caller: &IntakeCaller,
    mut request: ChatRequest,
    body: &[u8],
) -> Result<(PreparedChat, Option<RequestIntakeResult>), IntakeFailure> {
    let client_model = request.model.clone();
    let has_content = first_message_has_content(body);
    let (Some(server), Some(_auth)) = (caller.server.as_deref(), caller.auth.as_ref()) else {
        // core intake and replay strip controls when authenticated; the bare route strips them here
        strip_untrusted_root_controls(&mut request.passthrough);
        let stream = stream_caller(caller, None, body, client_model, &mut request);
        let prepared = PreparedChat {
            request,
            has_content,
            stream,
        };
        return Ok((prepared, None));
    };
    let mut outcome = request_setup::prepare(server, caller, &request, body)?;
    let result = Some(&outcome.result);
    let stream = stream_caller(caller, result, body, client_model, &mut outcome.request);
    let prepared = PreparedChat {
        request: outcome.request,
        has_content,
        stream,
    };
    Ok((prepared, Some(outcome.result)))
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
    caller: &IntakeCaller,
) -> Result<ChatDeployment, ProxyModelNotFoundError> {
    let model_text = model.map(str::to_owned);
    let scope = router_weights::scope(caller, model).await;
    let read_through = caller
        .server
        .as_ref()
        .and_then(|server_state| server_state.model_read_through.read_through.clone());
    let executor = Arc::clone(&state.executor);
    // the AsyncFn bound cannot prove Send for a captured reference, so the attempt owns its reads
    let attempt = move || {
        let shared_executor = Arc::clone(&executor);
        let shared_model = model_text.clone();
        let scoped = Arc::clone(&scope);
        async move {
            let text = shared_model.as_deref().unwrap_or("None");
            let route = route_endpoint("acompletion").unwrap_or("acompletion");
            let deployment = scoped
                .pick(&shared_executor)
                .map_err(|_error| ProxyModelNotFoundError::new(route, text, true))?;
            Ok(deployment.clone())
        }
    };
    route_with_read_through(model, read_through.as_deref(), attempt).await
}
