use std::collections::BTreeMap;

use axum::response::Response;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::{ImageState, Incoming, error};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::PreCallFailure;
use crate::routes::chat::call_hooks::failure::{RaisedAt, hook_exception};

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

pub(super) async fn hook_failed(
    state: &ImageState,
    incoming: &Incoming,
    data: &JsonMap,
    error: ProxyHookError,
) -> Response {
    state.hooks.failure(data, &incoming.auth, &error).await;
    let raised = PreCallFailure::Proxy(Box::new(hook_exception(error, RaisedAt::Handler)));
    let failure = error::pre_call_failure(&raised);
    error::render(&failure, &incoming.call_id, state.include_call_id)
}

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
