use std::ptr;
use std::sync::Arc;
use std::time::Instant;

use axum::response::Response;
use betterlite_core::operation::chat::first_message::first_message_has_content;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;

use crate::api::request_intake::{IntakeCaller, IntakeFailure};
use crate::app::inference::chat_stream::{DeploymentSlot, stream_caller};
use crate::route_read_through::route_with_read_through;
use crate::routing::router_weights::strip_untrusted_root_controls;
use crate::routing::simple_shuffle::pick_matching;
use crate::server::render::{FailureShape, plain_failure};

use super::{CallContext, ChatRouteState, PreparedChat};

// a route without the server on the request runs no pre-call step, so the controls the step strips go here
pub(super) fn bare_prepared(
    caller: &IntakeCaller,
    mut request: ChatRequest,
    body: &[u8],
) -> PreparedChat {
    let client_model = request.model.clone();
    strip_untrusted_root_controls(&mut request.passthrough);
    let stream = stream_caller(caller, body, client_model, &mut request);
    PreparedChat {
        request,
        has_content: first_message_has_content(body),
        stream,
        stepped: None,
    }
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

impl PreparedChat {
    // a startup row is the slot the stream's pricing reads; a deployment the live router added has none
    pub(super) fn routed(mut self, slot: Option<DeploymentSlot>, started: Instant) -> Self {
        let parts = if let Some(step) = &mut self.stepped {
            &mut step.parts
        } else if let Some(stream) = &mut self.stream {
            &mut stream.parts
        } else {
            return self;
        };
        if let Some(row) = slot {
            parts.extensions.insert((row, started));
        } else {
            parts.extensions.remove::<(DeploymentSlot, Instant)>();
        }
        self.request.retain_stream_usage = self.request.stream;
        self
    }
}

// a request without the server, or the prompt route, has no router, so it is served by a startup row of its model group
pub(super) async fn startup_row(
    state: &ChatRouteState,
    model: Option<&str>,
    caller: &IntakeCaller,
) -> Result<(ChatDeployment, DeploymentSlot), ProxyModelNotFoundError> {
    let model_text = model.map(str::to_owned);
    let read_through = caller
        .server
        .as_ref()
        .and_then(|server_state| server_state.model_read_through.read_through.clone());
    let executor = Arc::clone(&state.executor);
    // the AsyncFn bound cannot prove Send for a captured reference, so the attempt owns its reads
    let attempt = move || {
        let shared_executor = Arc::clone(&executor);
        let shared_model = model_text.clone();
        async move {
            let text = shared_model.as_deref().unwrap_or("None");
            let route = route_endpoint("acompletion").unwrap_or("acompletion");
            let group: Vec<&ChatDeployment> = shared_executor
                .deployments
                .iter()
                .filter(|row| row.model_group == text)
                .collect();
            let deployment = pick_matching(&shared_executor, text, &group, "a model group")
                .map_err(|_error| ProxyModelNotFoundError::new(route, text, true))?;
            // The generated id omits prices, so keep the selected row before cloning the deployment.
            let rows = &shared_executor.deployments;
            let index = rows
                .iter()
                .position(|row| ptr::addr_eq(row, deployment))
                .ok_or_else(|| ProxyModelNotFoundError::new(route, text, true))?;
            Ok((deployment.clone(), DeploymentSlot(index)))
        }
    };
    route_with_read_through(model, read_through.as_deref(), attempt).await
}
