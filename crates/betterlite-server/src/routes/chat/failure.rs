use axum::http::StatusCode;
use axum::response::Response;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::chat::ChatFailure;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatError;

use crate::server::failure;
use crate::server::render::{FailureShape, plain_failure};

use super::CallContext;

pub(super) fn not_found_failure(
    call: &CallContext<'_>,
    error: &ProxyModelNotFoundError,
) -> Response {
    let message = call
        .errors
        .redactor
        .redact_internal_details(&error.detail.error);
    tracing::warn!(error = %message, "chat request failed before dispatch");
    plain_failure(
        call,
        None,
        FailureShape {
            status: ProxyModelNotFoundError::STATUS,
            error_type: "invalid_request_error",
            param: None,
            message,
            repeat_message: true,
        },
    )
}

// what a dispatch failure raised, before the route answers it: a route error, an exception with its own status, or an internal error
pub(super) enum DispatchRaised {
    Route(ChatError),
    Status {
        status: u16,
        error_type: String,
        param: Option<String>,
        message: String,
    },
    Internal(String),
}

pub(super) fn raised(error: DispatchError) -> DispatchRaised {
    match error {
        DispatchError::Chat {
            source: ChatFailure::Route(route),
        } => DispatchRaised::Route(route),
        DispatchError::Chat {
            source: ChatFailure::InvalidControl { source },
        } => DispatchRaised::Status {
            status: StatusCode::BAD_REQUEST.as_u16(),
            error_type: "invalid_request_error".to_owned(),
            param: Some(source.param().to_owned()),
            message: source.to_string(),
        },
        DispatchError::Chat { source } => DispatchRaised::Internal(source.to_string()),
        DispatchError::Rules { source } => DispatchRaised::Internal(source.to_string()),
        DispatchError::DeadlineExpired { .. } => DispatchRaised::Route(ChatError::Timeout),
        DispatchError::MissingDeployment { model_id } => {
            DispatchRaised::Route(ChatError::UnknownModel { model: model_id })
        }
        DispatchError::Rejected {
            status,
            error_type,
            param,
            message,
            ..
        } => DispatchRaised::Status {
            status,
            error_type,
            param,
            message,
        },
        DispatchError::Embedding { .. }
        | DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. } => {
            DispatchRaised::Internal("the chat call could not be dispatched".to_owned())
        }
    }
}

pub(super) fn dispatch_failure(
    error: DispatchError,
    call: &CallContext<'_>,
    deployment: Option<&ChatDeployment>,
) -> Response {
    match raised(error) {
        DispatchRaised::Route(route) => failure(&route, call, deployment),
        DispatchRaised::Status {
            status,
            error_type,
            param,
            message,
        } => plain_failure(
            call,
            deployment,
            FailureShape {
                status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                error_type: &error_type,
                param,
                message,
                repeat_message: false,
            },
        ),
        DispatchRaised::Internal(message) => internal_failure(&message, call, deployment),
    }
}

pub(super) fn internal_failure(
    message: &str,
    call: &CallContext<'_>,
    deployment: Option<&ChatDeployment>,
) -> Response {
    let redacted = call.errors.redactor.redact_internal_details(message);
    plain_failure(
        call,
        deployment,
        FailureShape {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error_type: "internal_server_error",
            param: None,
            message: redacted,
            repeat_message: false,
        },
    )
}
