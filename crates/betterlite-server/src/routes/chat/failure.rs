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

pub(super) fn chat_failure(
    chat_error: &ChatFailure,
    call: &CallContext<'_>,
    deployment: Option<&ChatDeployment>,
) -> Response {
    if let ChatFailure::Route(route) = chat_error {
        return failure(route, call, deployment);
    }
    if let ChatFailure::InvalidControl { source } = chat_error {
        let param = Some(source.param().to_owned());
        return plain_failure(
            call,
            deployment,
            FailureShape {
                status: StatusCode::BAD_REQUEST,
                error_type: "invalid_request_error",
                param,
                message: source.to_string(),
                repeat_message: false,
            },
        );
    }
    internal_failure(&chat_error.to_string(), call, deployment)
}

pub(super) fn dispatch_failure(
    error: DispatchError,
    call: &CallContext<'_>,
    deployment: Option<&ChatDeployment>,
) -> Response {
    match error {
        DispatchError::Chat { source } => chat_failure(&source, call, deployment),
        DispatchError::Rules { source } => internal_failure(&source.to_string(), call, deployment),
        DispatchError::DeadlineExpired { .. } => failure(&ChatError::Timeout, call, deployment),
        DispatchError::MissingDeployment { model_id } => failure(
            &ChatError::UnknownModel { model: model_id },
            call,
            deployment,
        ),
        DispatchError::Rejected {
            status,
            error_type,
            param,
            message,
            ..
        } => plain_failure(
            call,
            deployment,
            rejection(status, &error_type, param, message),
        ),
        DispatchError::Native { status, source } => {
            let shape = rejection(
                status,
                openai_error_type_for(status),
                None,
                source.to_string(),
            );
            plain_failure(call, deployment, shape)
        }
        DispatchError::Embedding { .. }
        | DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. } => {
            internal_failure("the chat call could not be dispatched", call, deployment)
        }
    }
}

// the answer a dispatch rejection names: its status, or the one a native failure carries, with that type and param
fn rejection(
    status: u16,
    error_type: &str,
    param: Option<String>,
    message: String,
) -> FailureShape<'_> {
    FailureShape {
        status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        error_type,
        param,
        message,
        repeat_message: false,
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
