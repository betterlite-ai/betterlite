use std::sync::{Arc, PoisonError};

use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::image_generation::ImageRouteFailure;

use crate::api::image_routes::success::{Answer, Logging, failure_response};
use crate::api::image_routes::{ImageState, Incoming};
use crate::api::llm_api_exception::{
    FailureCall, LlmApiFailure, handle_llm_api_exception, logged_model_id,
};
use crate::api::vector_file_routes::failure::detail_response;
use crate::app::inference::router_calls::RouterCalls;
use crate::pre_call::failure::PreCallError;
use crate::state::ServerState;

// post_success raised after the call answered, so the failure step runs on the request's own state; a deferred success stays unlogged
pub(in crate::api::image_routes) async fn refused(
    state: &ImageState,
    server: &ServerState,
    calls: &RouterCalls,
    mut answer: Answer<'_>,
    refusal: ImageRouteFailure,
) -> Response {
    let Some(logging) = answer.logging.take() else {
        let call_id = &answer.incoming.call_id;
        return failure_response(state, &answer.data, &refusal, call_id).await;
    };
    let detail = JsonValue::String(refusal.message);
    let caught = LlmApiFailure::from((refusal.status, detail));
    logged_failure(state, server, calls, answer, (&logging, caught)).await
}

pub(super) async fn logged_failure(
    state: &ImageState,
    server: &ServerState,
    calls: &RouterCalls,
    answer: Answer<'_>,
    (logging, caught): (&Logging, LlmApiFailure),
) -> Response {
    let incoming = answer.incoming;
    let model_id = logged_model_id(&logging.lock().unwrap_or_else(PoisonError::into_inner));
    let call = FailureCall {
        key: &incoming.auth,
        data: answer.data,
        call_id: Some(&incoming.call_id),
        model_id: model_id.as_deref(),
        version: Some(env!("CARGO_PKG_VERSION")),
        redactor: &server.redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: state.detailed_timing,
        logging: Some(calls.images.attempts.exit.logging(logging)),
    };
    let result = handle_llm_api_exception(caught, call, &server.shared.proxy_logging).await;
    result.response(state.include_call_id)
}

// a rejected edit pre-call is the HTTPException base_process_llm_request raises before it shares a logging object
pub(in crate::api::image_routes) async fn pre_call_failed(
    state: &ImageState,
    incoming: &Incoming,
    error: PreCallError,
) -> Response {
    let Some(server) = incoming.parts.extensions.get::<Arc<ServerState>>() else {
        return detail_response(500, "missing server state for the image route");
    };
    let call = FailureCall {
        key: &incoming.auth,
        data: error.data,
        call_id: Some(&incoming.call_id),
        model_id: None,
        version: Some(env!("CARGO_PKG_VERSION")),
        redactor: &server.redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: state.detailed_timing,
        logging: None,
    };
    let caught = LlmApiFailure::from(error.failure);
    let result = handle_llm_api_exception(caught, call, &server.shared.proxy_logging).await;
    result.response(state.include_call_id)
}
