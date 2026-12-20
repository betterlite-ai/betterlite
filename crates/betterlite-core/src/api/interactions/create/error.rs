use crate::api::agents::item::error::ProviderFailure;
use crate::api::image_generation_call::error::resolution_failure;
use crate::api::interactions::utils::error::InteractionsUtilsError;
use crate::api::interactions::utils::error::InteractionsUtilsError::{
    NotAnObject, NotList, NotText,
};
use crate::api::responses_handler::error::InteractionsHandlerError;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_http::interactions::base::{ClientError, Params};
use betterlite_http::interactions::create::CreateInteractionError;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::secret::Redactor;
use std::convert::Infallible;
use std::error::Error as StdError;
use std::time::TryFromFloatSecsError;
use thiserror::Error;
#[derive(Debug, Error)]
pub enum InteractionCreateError<Provider, Call = Infallible>
where
    Provider: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    #[error(transparent)]
    Resolution(#[from] ResolutionError),
    #[error(transparent)]
    OptionalParams(#[from] InteractionsUtilsError),
    #[error(transparent)]
    Client(Box<ClientError>),
    #[error("the interaction logging state is missing")]
    LoggingMissing,
    #[error(transparent)]
    Logging(#[from] LoggingStateError),
    #[error("the request timeout of {seconds} seconds is not a usable duration")]
    Timeout {
        seconds: f64,
        #[source]
        source: TryFromFloatSecsError,
    },
    #[error("the interaction input could not be serialized")]
    Input(#[source] serde_json::Error),
    #[error("{0}")]
    Native(#[source] Box<CreateInteractionError<Provider>>),
    #[error("{0}")]
    Bridge(#[source] Box<InteractionsHandlerError<Call>>),
}
#[derive(Clone, Debug)]
pub(crate) struct FailureContext {
    pub(crate) model: Option<String>,
    pub(crate) provider: String,
    pub(crate) completion_kwargs: Params,
    pub(crate) extra_kwargs: Params,
}
#[derive(Debug, Error)]
#[error("{error}")]
pub struct InteractionCreateFailure<Provider, Call = Infallible>
where
    Provider: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    #[source]
    pub error: InteractionCreateError<Provider, Call>,
    pub class: ErrorClass,
    pub model: String,
    pub custom_llm_provider: String,
    pub completion_kwargs: Params,
    pub extra_kwargs: Params,
}
#[must_use]
pub fn failure<Provider, Call>(
    error: InteractionCreateError<Provider, Call>,
    context: FailureContext,
    redactor: &Redactor,
) -> InteractionCreateFailure<Provider, Call>
where
    Provider: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    let class = failure_class(&error, &context, redactor);
    InteractionCreateFailure {
        error,
        class,
        model: context.model.unwrap_or_default(),
        custom_llm_provider: context.provider,
        completion_kwargs: context.completion_kwargs,
        extra_kwargs: context.extra_kwargs,
    }
}
fn failure_class<Provider, Call>(
    error: &InteractionCreateError<Provider, Call>,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass
where
    Provider: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    match error {
        InteractionCreateError::Resolution(carried) => resolution_class(carried, context, redactor),
        InteractionCreateError::OptionalParams(carried) => {
            optional_class(carried, &context.provider)
        }
        InteractionCreateError::Client(carried) => {
            client_class(carried.as_ref(), &error.to_string(), context, redactor)
        }
        InteractionCreateError::Native(carried) => match carried.as_ref() {
            CreateInteractionError::Client(client) | CreateInteractionError::Parameters(client) => {
                client_class(client, &error.to_string(), context, redactor)
            }
            CreateInteractionError::Provider(provider) => {
                provider_class(provider, context, redactor)
            }
            CreateInteractionError::Input(_) | CreateInteractionError::Transport(_) => {
                value_class(error.to_string(), context, redactor)
            }
        },
        InteractionCreateError::Bridge(carried) => bridge_class(carried, context, redactor),
        InteractionCreateError::LoggingMissing
        | InteractionCreateError::Logging(_)
        | InteractionCreateError::Timeout { .. }
        | InteractionCreateError::Input(_) => value_class(error.to_string(), context, redactor),
    }
}
fn resolution_class(
    error: &ResolutionError,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass {
    let mut raw = resolution_failure(&error.to_string(), context.model.as_deref());
    raw.custom_llm_provider.clone_from(&context.provider);
    dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
}
fn optional_class(error: &InteractionsUtilsError, provider: &str) -> ErrorClass {
    let field = match error {
        NotText { field } | NotAnObject { field } | NotList { field } => *field,
    };
    field_class(error.to_string(), field, provider)
}
fn provider_class<Provider: ProviderFailure>(
    provider: &Provider,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass {
    let raw = raw_exception(provider.message(), Some(provider.status_code()), context);
    dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
}
fn bridge_class<Call>(
    error: &InteractionsHandlerError<Call>,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass
where
    Call: StdError + Send + Sync + 'static,
{
    let source = error
        .source()
        .map_or_else(|| error.to_string(), ToString::to_string);
    value_class(source, context, redactor)
}
fn client_class(
    carried: &ClientError,
    error_text: &str,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass {
    match carried {
        ClientError::FieldType { field, expected } => field_class(
            format!("litellm_params.{field} must be {expected}"),
            field,
            &context.provider,
        ),
        ClientError::UnknownProvider { provider } => {
            ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::for_provider(
                carried.to_string(),
                Some(String::new()),
                provider,
            )))
        }
        ClientError::Tls(_) | ClientError::Build(_) => {
            value_class(error_text.to_owned(), context, redactor)
        }
    }
}
fn raw_exception(
    message: String,
    status_code: Option<u16>,
    context: &FailureContext,
) -> RawException {
    RawException {
        model: context.model.clone().unwrap_or_default(),
        custom_llm_provider: context.provider.clone(),
        error_str: message.clone(),
        status_code,
        status_code_is_synthesized: false,
        message: Some(message),
        body: None,
        exception_type: String::new(),
    }
}
fn value_class(message: String, context: &FailureContext, redactor: &Redactor) -> ErrorClass {
    let mut raw = raw_exception(message, None, context);
    "ValueError".clone_into(&mut raw.exception_type);
    dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
}
fn field_class(message: String, field: &str, provider: &str) -> ErrorClass {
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
