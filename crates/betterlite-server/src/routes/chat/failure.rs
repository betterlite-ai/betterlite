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
        DispatchError::Chat {
            source: ChatFailure::Route(route),
        } => DispatchRaised::Route(route),
        DispatchError::Chat {
            source: ChatFailure::InvalidControl { source },
        } => status_error(
            StatusCode::BAD_REQUEST.as_u16(),
            Some(source.param().to_owned()),
            source.to_string(),
        ),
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
        } => DispatchRaised::Status(Rejected {
            status,
            error_type,
            param,
            message,
        }),
        DispatchError::Native { status, source } => status_error(status, None, source.to_string()),
        DispatchError::Embedding { .. }
        | DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. } => {
            DispatchRaised::Internal("the chat call could not be dispatched".to_owned())
        }
    }
}

fn status_error(status: u16, param: Option<String>, message: String) -> DispatchRaised {
    DispatchRaised::Status(Rejected {
        status,
        error_type: openai_error_type_for(status).to_owned(),
        param,
        message,
    })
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
