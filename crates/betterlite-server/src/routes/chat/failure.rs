use axum::http::StatusCode;
use axum::response::Response;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::chat::ChatFailure;
use betterlite_error::proxy_exception::openai_error_type_for;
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
    Status(Rejected),
    Internal(String),
}

pub(super) struct Rejected {
    pub(super) status: u16,
    pub(super) error_type: String,
    pub(super) param: Option<String>,
    pub(super) message: String,
}

pub(super) fn raised(error: DispatchError) -> DispatchRaised {
    match error {
        DispatchError::Chat { source } => chat_raised(source),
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
        } => DispatchRaised::Status(Rejected {
            status,
            error_type,
            param,
            message,
        }),
        // an xAI or Mistral native failure answers its own status with the type openai names for it
        DispatchError::Native { status, source } => DispatchRaised::Status(Rejected {
            status,
            error_type: openai_error_type_for(status).to_owned(),
            param: None,
            message: source.to_string(),
        }),
        DispatchError::Embedding { .. }
        | DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. } => {
            DispatchRaised::Internal("the chat call could not be dispatched".to_owned())
        }
    }
}

// what the chat operation itself failed with: a route error, a refused control with its param, or an internal error
fn chat_raised(source: ChatFailure) -> DispatchRaised {
    match source {
        ChatFailure::Route(route) => DispatchRaised::Route(route),
        ChatFailure::InvalidControl { source } => DispatchRaised::Status(Rejected {
            status: StatusCode::BAD_REQUEST.as_u16(),
            error_type: "invalid_request_error".to_owned(),
            param: Some(source.param().to_owned()),
            message: source.to_string(),
        }),
        internal @ (ChatFailure::Internal { .. } | ChatFailure::Mismatched) => {
            DispatchRaised::Internal(internal.to_string())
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
        DispatchRaised::Status(rejected) => rejected_failure(rejected, call, deployment),
        DispatchRaised::Internal(message) => internal_failure(&message, call, deployment),
    }
}

pub(super) fn internal_failure(
    message: &str,
    call: &CallContext<'_>,
    deployment: Option<&ChatDeployment>,
) -> Response {
    let redacted = call.errors.redactor.redact_internal_details(message);
    let rejected = Rejected {
        status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
        error_type: "internal_server_error".to_owned(),
        param: None,
        message: redacted,
    };
    rejected_failure(rejected, call, deployment)
}

// an exception's own status, type and param, its message never repeated in provider_specific_fields
fn rejected_failure(
    rejected: Rejected,
    call: &CallContext<'_>,
    deployment: Option<&ChatDeployment>,
) -> Response {
    let status = StatusCode::from_u16(rejected.status);
    let shape = FailureShape {
        status: status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        error_type: &rejected.error_type,
        param: rejected.param,
        message: rejected.message,
        repeat_message: false,
    };
    plain_failure(call, deployment, shape)
}
