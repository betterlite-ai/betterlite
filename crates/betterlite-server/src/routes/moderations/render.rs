use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::operation::moderation::ModerationFailure;
use betterlite_error::envelope::error_body_call_id;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use super::hooks::Failure;
use crate::app::inference::handler_hooks::handler_error;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::MessagesCallError;
use crate::routes::chat::call_hooks::failure::{RaisedAt, exception_response, hook_exception};
use crate::routes::chat::headers::failure_headers;
use crate::server::{ErrorBody, ErrorObject};

pub(super) fn render_failure(failure: Failure, call_id: &str, include_call_id: bool) -> Response {
    let problem = match failure {
        Failure::Call(problem) => problem,
        Failure::Hook(ProxyHookError::Provider { status, message }) => {
            ModerationFailure::plain(status, Some("None"), &message)
        }
        Failure::Hook(error) => {
            let exception = hook_exception(handler_error(error), RaisedAt::Clause);
            return exception_response(&exception, Some(call_id), include_call_id);
        }
    };
    let status = StatusCode::from_u16(problem.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorBody {
        error: ErrorObject {
            message: problem.message,
            error_type: problem.error_type,
            param: problem.param,
            code: problem.code.unwrap_or_else(|| problem.status.to_string()),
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

// the moderation_model fallback's refusal when neither the request nor general_settings names a model
pub(super) fn refusal() -> ModerationFailure {
    ModerationFailure {
        status: 400,
        error_type: Some(String::from("invalid_request_error")),
        param: Some(String::from("model")),
        code: Some(String::from("moderation_model_required")),
        message: String::from(
            "the request names no moderation model and general_settings.moderation_model is not set",
        ),
    }
}

// the handler's except over route_request: ProxyException(message, type, param, code=status_code), whose code a router with no deployment turns into 429
pub(super) fn routed_failure(error: &MessagesCallError) -> ModerationFailure {
    let (status, error_type, param) = match error {
        MessagesCallError::Call(call) => (
            call.status.unwrap_or(500),
            call.error_type.clone(),
            call.param.clone(),
        ),
        MessagesCallError::Steps(_)
        | MessagesCallError::Context(_)
        | MessagesCallError::Blocked
        | MessagesCallError::MissingModel
        | MessagesCallError::NotFound(_)
        | MessagesCallError::UserConfig => (
            error.status(),
            Some(String::from("None")),
            Some(String::from("None")),
        ),
    };
    let raised = ProxyException::new(ProxyExceptionInit {
        message: error.to_string(),
        error_type: error_type.clone().unwrap_or_default(),
        param: param.clone(),
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    ModerationFailure {
        status: raised.code.parse().unwrap_or(status),
        error_type,
        param,
        code: Some(raised.code),
        message: raised.message,
    }
}
