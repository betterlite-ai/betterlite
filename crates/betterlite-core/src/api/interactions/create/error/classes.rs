use super::sanitize::without_credential;
use super::{ClassScope, FailureContext, OperationFailure};
use crate::api::agents::item::error::ProviderFailure;
use crate::api::image_generation_call::error::resolution_failure;
use crate::api::interactions::utils::error::InteractionsUtilsError;
use crate::api::interactions::utils::error::InteractionsUtilsError::{
    NotAnObject, NotList, NotText,
};
use crate::api::responses_handler::error::InteractionsHandlerError;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::details::{ResponseDetails, TimeoutDetails, TimeoutStatus};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_http::interactions::base::{ClientError, RequestFailure};
use betterlite_http::interactions::create::CreateInteractionError;
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::secret::Redactor;
use std::error::Error as StdError;
use std::io::{Error as IoError, ErrorKind};
const REQWEST_TIMEOUT_MARKER: &str = "operation timed out";
fn error_context<'fields>(
    message: &str,
    context: &FailureContext,
    redactor: &Redactor,
    body_fields: Option<(&'fields str, &'fields str, &'fields str)>,
) -> ErrorContext {
    let (body_type, body_param, body_code) = match body_fields {
        Some((kind, param, code)) => (
            Some(kind.to_owned()),
            Some(param.to_owned()),
            Some(code.to_owned()),
        ),
        None => (None, None, None),
    };
    ErrorContext {
        message: redactor.redact_string(&without_credential(message, context.credential.as_ref())),
        model: context.model.clone(),
        provider: Some(context.provider.clone()),
        max_retries: None,
        num_retries: None,
        body_type,
        body_param,
        body_code,
    }
}
pub(super) fn resolution_class(
    error: &ResolutionError,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass {
    let raw = resolution_failure(&error.to_string(), context.model.as_deref());
    let message = raw.message.unwrap_or(raw.error_str);
    let details = error_context(&message, context, redactor, None);
    ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::with_status(
        details,
        Some(400),
    )))
}
pub(super) fn optional_class(error: &InteractionsUtilsError, provider: &str) -> ErrorClass {
    let field = match error {
        NotText { field } | NotAnObject { field } | NotList { field } => *field,
    };
    field_class(error.to_string(), field, provider)
}
pub(super) fn bridge_class<Call>(
    error: &InteractionsHandlerError<Call>,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass
where
    Call: OperationFailure,
{
    match error {
        InteractionsHandlerError::Transform(source) => {
            value_class(&source.to_string(), context, redactor)
        }
        InteractionsHandlerError::Call(source) => {
            let model = context.model.as_deref().unwrap_or_default();
            source.operation_class(&ClassScope {
                provider: &context.provider,
                model,
                redactor,
                credential: context.credential.as_ref(),
            })
        }
    }
}
pub(super) fn client_class(
    carried: &ClientError,
    error_text: &str,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass {
    if let ClientError::FieldType { field, expected } = carried {
        return field_class(
            format!("litellm_params.{field} must be {expected}"),
            field,
            &context.provider,
        );
    }
    if let ClientError::UnknownProvider { provider } = carried {
        return ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::for_provider(
            carried.to_string(),
            Some(String::new()),
            provider,
        )));
    }
    value_class(error_text, context, redactor)
}
pub(super) fn native_class<Provider, Call>(
    error: &super::InteractionCreateError<Provider, Call>,
    carried: &CreateInteractionError<Provider>,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass
where
    Provider: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    match carried {
        CreateInteractionError::Client(client) | CreateInteractionError::Parameters(client) => {
            client_class(client, &error.to_string(), context, redactor)
        }
        CreateInteractionError::Provider(provider) => {
            let raw = raw_exception(&provider.message(), Some(provider.status_code()), context);
            dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
        }
        CreateInteractionError::Transport(RequestFailure::Transport(source))
            if source.is_timeout() =>
        {
            timeout_class(redactor)
        }
        CreateInteractionError::Transport(RequestFailure::Body(source))
            if body_timed_out(source) =>
        {
            timeout_class(redactor)
        }
        CreateInteractionError::Input(_) | CreateInteractionError::Transport(_) => {
            value_class(&error.to_string(), context, redactor)
        }
    }
}
// reqwest's blocking body reader reports its deadline as an io::Error wrapping a reqwest error whose source is a private "operation timed out" marker
fn body_timed_out(source: &IoError) -> bool {
    if source.kind() == ErrorKind::TimedOut {
        return true;
    }
    let mut cause = source
        .get_ref()
        .map(|inner| -> &(dyn StdError + 'static) { inner });
    while let Some(found) = cause {
        if found.to_string() == REQWEST_TIMEOUT_MARKER {
            return true;
        }
        cause = found.source();
    }
    false
}
fn raw_exception(
    message: &str,
    status_code: Option<u16>,
    context: &FailureContext,
) -> RawException {
    // the dispatcher cuts provider text at 16 KiB, so a key split by that cut must go before it
    let scrubbed = without_credential(message, context.credential.as_ref());
    RawException {
        model: context.model.clone().unwrap_or_default(),
        custom_llm_provider: context.provider.clone(),
        error_str: scrubbed.clone(),
        status_code,
        status_code_is_synthesized: false,
        message: Some(scrubbed),
        body: None,
        exception_type: String::new(),
    }
}
pub(super) fn timeout_class(redactor: &Redactor) -> ErrorClass {
    let context = ErrorContext {
        message: redactor.redact_string("Connection timed out"),
        model: Some(String::from("default-model-name")),
        provider: Some(String::from("litellm-httpx-handler")),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    ErrorClass::Timeout(Box::new(TimeoutDetails {
        context,
        original_status: TimeoutStatus(408),
    }))
}
pub(super) fn value_class(
    message: &str,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass {
    let mut raw = raw_exception(message, None, context);
    "ValueError".clone_into(&mut raw.exception_type);
    dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
}
pub(super) fn field_class(message: String, field: &str, provider: &str) -> ErrorClass {
    let context = ErrorContext {
        message,
        model: Some(String::new()),
        provider: Some(provider.to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: Some(field.to_owned()),
        body_code: None,
    };
    ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::with_status(context, None)))
}

mod tests;
