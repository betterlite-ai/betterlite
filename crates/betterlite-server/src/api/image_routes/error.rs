use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::image_routes::ImageRouteBodyError;
use betterlite_core::api::request_destination::error::RequestDestinationError;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_error::envelope::error_body_call_id;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_openai::image_edits::error::ImageEditError;
use betterlite_openai::image_generation::reply::ImageReplyError;
use std::collections::BTreeMap;

use super::ImageState;
use super::failure::edit_failed;
use super::success::Answer;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::llm_api_exception::convert::RouteCallError;
use crate::app::inference::failure_logging::{HookStep, hook_step};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::MessagesCallError;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::routes::chat::headers::failure_headers;
use crate::server::{ErrorBody, ErrorObject};
use crate::state::ServerState;

pub(super) fn render(
    failure: &ImageRouteFailure,
    call_id: &str,
    include_call_id: bool,
) -> Response {
    let status = StatusCode::from_u16(failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorBody {
        error: ErrorObject {
            message: failure.message.clone(),
            error_type: failure.error_type.clone(),
            param: failure.param.clone(),
            code: failure
                .code
                .clone()
                .unwrap_or_else(|| failure.status.to_string()),
            provider_specific_fields: None,
            litellm_call_id: error_body_call_id(include_call_id, Some(call_id)).map(str::to_owned),
        },
    };
    (
        status,
        failure_headers(None, None, call_id, None),
        Json(body),
    )
        .into_response()
}

fn bounded(status: u16) -> u16 {
    if (400..=599).contains(&status) {
        status
    } else {
        500
    }
}

pub(super) fn provider_failure(status: u16, message: String) -> ImageRouteFailure {
    let bounded_status = bounded(status);
    // openai_error_type falls back to the status map, except litellm.RateLimitError's own throttling type
    let error_type = if bounded_status == 429 {
        "throttling_error"
    } else {
        openai_error_type_for(bounded_status)
    };
    ImageRouteFailure {
        status: bounded_status,
        error_type: Some(String::from(error_type)),
        param: None,
        code: None,
        message,
    }
}

// the error objects LiteLLM raises carry their own type, param and code, and the envelope copies them
fn carried_failure(
    status: u16,
    error_type: &str,
    param: Option<&str>,
    code: &str,
    message: String,
) -> ImageRouteFailure {
    ImageRouteFailure {
        status,
        error_type: (!error_type.is_empty()).then_some(error_type.to_owned()),
        param: param.map(str::to_owned),
        code: Some(code.to_owned()),
        message,
    }
}

pub(super) fn body_failure(error: &ImageRouteBodyError) -> ImageRouteFailure {
    match error {
        ImageRouteBodyError::Limit(limit) => {
            let fields = limit.fields();
            carried_failure(
                fields.status,
                fields.error_type,
                Some(fields.param),
                fields.code,
                limit.to_string(),
            )
        }
        ImageRouteBodyError::Decode(source) => provider_failure(500, source.to_string()),
    }
}

pub(super) fn destination_failure(error: &RequestDestinationError) -> ImageRouteFailure {
    let facts = error.facts();
    carried_failure(
        facts.status,
        facts.error_type,
        facts.param,
        facts.code,
        error.to_string(),
    )
}

pub(super) async fn failed(
    state: &ImageState,
    server: &ServerState,
    answer: &Answer<'_>,
    failure: RouteCallError,
) -> Response {
    if answer.logging.is_some() {
        return edit_failed(state, answer, LlmApiFailure::from(failure)).await;
    }
    let incoming = answer.incoming;
    let image = generation_failure(&failure.error);
    let error = ProxyHookError::from(&LlmApiFailure::from(failure));
    let hook = HookStep {
        data: &answer.data,
        error: &error,
        key: &incoming.auth,
        route: Some(incoming.parts.uri.path()),
    };
    // this is the generation's one failure hook, so the answer skips the port's
    let _replacement = hook_step(&server.shared.proxy_logging, hook, None).await;
    render(&image, &incoming.call_id, state.include_call_id)
}

// the generation handler re-raises a hook's error as a ProxyException with the error's own status, else 500
pub(super) fn hook_failure(error: &ProxyHookError) -> ImageRouteFailure {
    match error {
        ProxyHookError::Proxy(exception) => proxy_failure(exception),
        ProxyHookError::Http { status, detail } => http_failure(*status, detail),
        ProxyHookError::GuardrailRaised {
            message, status, ..
        }
        | ProxyHookError::Provider { status, message } => {
            provider_failure(*status, message.clone())
        }
        ProxyHookError::RejectedRequest { message, .. } => provider_failure(400, message.clone()),
        other @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::Other(_)) => provider_failure(500, other.to_string()),
    }
}

fn http_failure(status: u16, message: &str) -> ImageRouteFailure {
    let bounded_status = bounded(status);
    let error_type = openai_error_type_for(bounded_status);
    ImageRouteFailure::plain(bounded_status, Some(error_type), message)
}

fn proxy_failure(exception: &ProxyException) -> ImageRouteFailure {
    let status = exception.code.parse::<u16>().ok().map_or(500, bounded);
    let carried = exception.error_type.as_str();
    let error_type = if carried.is_empty() || carried == "None" {
        openai_error_type_for(status)
    } else {
        carried
    };
    ImageRouteFailure {
        status,
        error_type: Some(error_type.to_owned()),
        param: exception.param.clone(),
        code: Some(status.to_string()),
        message: exception.message.clone(),
    }
}

fn generation_failure(error: &MessagesCallError) -> ImageRouteFailure {
    let status = error.status();
    let exception = ProxyException::new(ProxyExceptionInit {
        message: error.to_string(),
        error_type: String::new(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    // ProxyException can change the HTTP status from the message after the error type is chosen.
    let mut failure = provider_failure(status, exception.message);
    failure.status = exception.code.parse().unwrap_or(500);
    if let MessagesCallError::Call(raised) = error {
        failure.error_type = raised.error_type.clone().or(failure.error_type);
        failure.param.clone_from(&raised.param);
    }
    failure
}

pub(super) fn unknown_model(model: &str) -> ImageRouteFailure {
    ImageRouteFailure::plain(
        400,
        Some("invalid_request_error"),
        &format!("no model_list entry serves the model {model}"),
    )
}

pub(super) fn pre_call_failure(error: &PreCallError) -> ImageRouteFailure {
    match &error.failure {
        PreCallFailure::Http { status, detail } => {
            let message = detail
                .as_str()
                .map_or_else(|| detail.to_string(), str::to_owned);
            http_failure(*status, &message)
        }
        PreCallFailure::Proxy(exception) => proxy_failure(exception),
        PreCallFailure::RateLimited(limit) => provider_failure(429, limit.message.clone()),
    }
}

pub(super) fn dispatch_failure(error: &DispatchError) -> ImageRouteFailure {
    if let DispatchError::Rejected {
        status,
        error_type,
        param,
        code,
        message,
    } = error
    {
        return carried_failure(*status, error_type, param.as_deref(), code, message.clone());
    }
    if let DispatchError::MissingDeployment { model_id } = error {
        return unknown_model(model_id);
    }
    provider_failure(500, error.to_string())
}

pub(super) fn edit_message(error: &ImageEditError) -> String {
    match error {
        ImageEditError::OpenAi(openai) => openai.message.clone(),
        ImageEditError::Reply(ImageReplyError::ResponseObject { message, .. }) => message.clone(),
        other @ (ImageEditError::ApiBase(_)
        | ImageEditError::HeaderName(_)
        | ImageEditError::HeaderValue(_)
        | ImageEditError::Authorization(_)
        | ImageEditError::MultipleImages
        | ImageEditError::Reply(_)) => other.to_string(),
    }
}
