use betterlite_core::api::assistant_read_delete::error::AssistantReadDeleteError;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::AssistantSdkError;
use betterlite_core::api::assistant_run_sdk::error::{AssistantRunError, RunFailure};
use betterlite_error::envelope::WireField;
use betterlite_error::error::ErrorClass;

use crate::api::assistant_dispatch::error::{AssistantDispatchError, AssistantFailure};

use super::ExceptionView;
use super::provider::provider_exception;

// the litellm exception class run_thread's except sees, with exception_type's attributes
pub(crate) fn class_exception(message: String, class: &ErrorClass) -> ExceptionView {
    let metadata = class.metadata();
    ExceptionView {
        detail: matches!(class, ErrorClass::RateLimit(_)).then(|| message.clone()),
        message,
        error_type: metadata.error_type,
        param: metadata.param,
        code: metadata
            .openai_code
            .map_or(WireField::Null, WireField::Text),
        status: Some(metadata.status_code),
    }
}

fn assistant_failure(failure: &AssistantFailure) -> ExceptionView {
    ExceptionView {
        detail: (failure.class == "RateLimitError").then(|| failure.message.clone()),
        message: failure.message.clone(),
        error_type: failure.kind.clone(),
        param: failure.param.clone(),
        code: failure.code.clone(),
        status: failure.status,
    }
}

fn read_delete_exception(error: &AssistantReadDeleteError<AssistantSdkError>) -> ExceptionView {
    let Some(fields) = error.fields() else {
        return ExceptionView::plain(error.to_string());
    };
    let text = error.to_string();
    let message = if fields.prefixed {
        format!("litellm.{}: {text}", fields.class)
    } else {
        text
    };
    ExceptionView {
        message,
        error_type: fields
            .error_type
            .map_or(WireField::Null, |kind| WireField::Text(kind.to_owned())),
        param: WireField::Null,
        code: WireField::Null,
        status: fields.status,
        detail: None,
    }
}

fn mapped_exception(failure: &RunFailure) -> ExceptionView {
    class_exception(failure.message.clone(), &failure.class)
}

// the exception the run SDK's own call raised, as the route's except reads it
pub(crate) fn run_exception(error: &AssistantRunError) -> ExceptionView {
    match error {
        // litellm raises BadRequestError with a 400 response and no body, so its attributes are null
        AssistantRunError::Unsupported { .. } => ExceptionView {
            message: format!("litellm.BadRequestError: {error}"),
            error_type: WireField::Null,
            param: WireField::Null,
            code: WireField::Null,
            status: Some(400),
            detail: None,
        },
        AssistantRunError::Mapped(failure) => mapped_exception(failure),
        AssistantRunError::Dispatch(source) => match source {
            betterlite_azure::assistants::error::AssistantsRunError::Runs(inner) => {
                provider_exception(inner)
            }
            betterlite_azure::assistants::error::AssistantsRunError::Client(_)
            | betterlite_azure::assistants::error::AssistantsRunError::Encode(_) => {
                ExceptionView::plain(source.to_string())
            }
        },
        AssistantRunError::DuplicateStream
        | AssistantRunError::Timeout(_)
        | AssistantRunError::InvalidTimeout { .. }
        | AssistantRunError::InvalidTimeoutText { .. }
        | AssistantRunError::InvalidExtraBody => ExceptionView::plain(error.to_string()),
    }
}

pub(crate) fn dispatch_exception(error: &AssistantDispatchError) -> ExceptionView {
    match error {
        AssistantDispatchError::Exception { message }
        | AssistantDispatchError::TypeError { message }
        | AssistantDispatchError::Invalid { message } => ExceptionView::plain(message.clone()),
        AssistantDispatchError::KeyError { key } => ExceptionView::plain(format!("'{key}'")),
        AssistantDispatchError::Definitions(source) => ExceptionView::plain(source.to_string()),
        AssistantDispatchError::Failure { failure } => assistant_failure(failure),
        AssistantDispatchError::ReadDelete(source) => read_delete_exception(source),
        AssistantDispatchError::Thread { failure } => {
            let message = failure.error.to_string();
            class_exception(message, &failure.class)
        }
        AssistantDispatchError::Message(failure) => {
            let message = failure.error.to_string();
            class_exception(message, &failure.class)
        }
        AssistantDispatchError::Run(source) => run_exception(source),
    }
}
