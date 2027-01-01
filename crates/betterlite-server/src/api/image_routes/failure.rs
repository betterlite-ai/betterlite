use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use axum::response::Response;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::success::Answer;
use super::{ImageState, Incoming, error};
use crate::api::llm_api_exception::{
    FailureCall, LlmApiFailure, handle_llm_api_exception, logged_model_id,
};
use crate::api::vector_file_routes::failure::detail_response;
use crate::app::inference::router_calls::router_calls;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::failure::{RaisedAt, hook_exception};
use crate::state::ServerState;

// the generation handler's except clause: the failure hook sees the raised error, then the route raises its own
pub(super) async fn failure_response(
    state: &ImageState,
    incoming: &Incoming,
    data: &JsonMap,
    failure: &ImageRouteFailure,
) -> Response {
    let raised = ProxyHookError::Proxy(Box::new(raised_exception(failure)));
    state.hooks.failure(data, &incoming.auth, &raised).await;
    error::render(failure, &incoming.call_id, state.include_call_id)
}

// a post-call hook's raise: the edit answers through its route step, generation through its failure hook and its own error
pub(super) async fn hook_failed(
    state: &ImageState,
    answer: &Answer<'_>,
    error: ProxyHookError,
) -> Response {
    if answer.logging.is_some() {
        return edit_failed(state, answer, LlmApiFailure::from(error)).await;
    }
    let incoming = answer.incoming;
    state
        .hooks
        .failure(&answer.data, &incoming.auth, &error)
        .await;
    // the generation handler re-raises a hook's error as the ProxyException a handler raises
    let failure = error::proxy_failure(&hook_exception(error, RaisedAt::Handler));
    error::render(&failure, &incoming.call_id, state.include_call_id)
}

// _handle_llm_api_exception: every edit failure answers here, and it runs the failure hook itself
pub(super) async fn edit_failed(
    state: &ImageState,
    answer: &Answer<'_>,
    caught: LlmApiFailure,
) -> Response {
    let incoming = answer.incoming;
    let Some(server) = incoming.parts.extensions.get::<Arc<ServerState>>() else {
        return detail_response(500, "missing server state for the image route");
    };
    let (model_id, logging) = match &answer.logging {
        Some(shared) => match router_calls(server) {
            Ok(calls) => {
                let held = shared.lock().unwrap_or_else(PoisonError::into_inner);
                let logged = logged_model_id(&held);
                drop(held);
                (logged, Some(calls.images.attempts.exit.logging(shared)))
            }
            Err(problem) => return detail_response(500, &problem.to_string()),
        },
        None => (None, None),
    };
    let call = FailureCall {
        key: &incoming.auth,
        data: answer.data.clone(),
        call_id: Some(&incoming.call_id),
        model_id: model_id.as_deref(),
        version: Some(env!("CARGO_PKG_VERSION")),
        redactor: &server.redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: state.detailed_timing,
        logging,
    };
    let result = handle_llm_api_exception(caught, call, &server.shared.proxy_logging).await;
    result.response(state.include_call_id)
}

// the error the generation handler raised before its except clause, as the failure hook receives it
fn raised_exception(failure: &ImageRouteFailure) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: failure.message.clone(),
        error_type: failure.error_type.clone().unwrap_or_default(),
        param: failure.param.clone(),
        code: ExceptionCode::Status(i64::from(failure.status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
