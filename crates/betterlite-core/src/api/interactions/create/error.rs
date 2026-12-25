mod classes;
pub mod operation;
mod sanitize;
use self::classes::{
    bridge_class, client_class, field_class, native_class, optional_class, resolution_class,
    timeout_class, value_class,
};
use self::operation::{ClassScope, OperationFailure};
use super::limits::limit_class;
use crate::api::agents::item::error::ProviderFailure;
use crate::api::api_boundaries::ApiLimitError;
use crate::api::interactions::utils::error::InteractionsUtilsError;
use crate::api::responses_handler::error::InteractionsHandlerError;
use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::{ClientError, Params};
use betterlite_http::interactions::create::CreateInteractionError;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_models::headers::affinity::AffinityError;
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::secret::Redactor;
use secrecy::SecretString;
use std::convert::Infallible;
use std::error::Error as StdError;
use std::fmt;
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
    Affinity(#[from] AffinityError),
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error("{field} is a named argument and cannot be passed in kwargs")]
    DuplicateArgument { field: &'static str },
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
    #[error("the call deadline has passed before the request was sent")]
    DeadlineExceeded,
    #[error("the interaction input could not be serialized")]
    Input(#[source] serde_json::Error),
    #[error("{0}")]
    Native(#[source] Box<CreateInteractionError<Provider>>),
    #[error("{0}")]
    Bridge(#[source] Box<InteractionsHandlerError<Call>>),
}
#[derive(Clone, Debug, Default)]
pub(crate) struct FailureContext {
    pub(crate) model: Option<String>,
    pub(crate) provider: String,
    pub(crate) completion_kwargs: Params,
    pub(crate) extra_kwargs: Params,
    pub(crate) credential: Option<SecretString>,
}
impl FailureContext {
    fn class_scope<'scope>(&'scope self, redactor: &'scope Redactor) -> ClassScope<'scope> {
        ClassScope {
            provider: &self.provider,
            model: self.model.as_deref().unwrap_or_default(),
            redactor,
            credential: self.credential.as_ref(),
        }
    }
}
#[derive(Error)]
#[error("{message}")]
pub struct InteractionCreateFailure<Provider, Call = Infallible>
where
    Provider: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    #[source]
    pub error: InteractionCreateError<Provider, Call>,
    pub message: String,
    pub class: ErrorClass,
    pub model: String,
    pub custom_llm_provider: String,
    pub completion_kwargs: Params,
    pub extra_kwargs: Params,
}
impl<Provider, Call> fmt::Debug for InteractionCreateFailure<Provider, Call>
where
    Provider: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    // the source error is left out since it can still hold the raw provider text
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InteractionCreateFailure")
            .field("message", &self.message)
            .field("class", &self.class)
            .field("model", &self.model)
            .field("custom_llm_provider", &self.custom_llm_provider)
            .field(
                "completion_kwargs",
                &sanitize::masked(&self.completion_kwargs),
            )
            .field("extra_kwargs", &sanitize::masked(&self.extra_kwargs))
            .finish_non_exhaustive()
    }
}
#[must_use]
pub(crate) fn failure<Provider, Call>(
    error: InteractionCreateError<Provider, Call>,
    context: FailureContext,
    redactor: &Redactor,
) -> Box<InteractionCreateFailure<Provider, Call>>
where
    Provider: ProviderFailure,
    Call: OperationFailure,
{
    let credential = context.credential.as_ref();
    let mut class = failure_class(&error, &context, redactor);
    sanitize::scrub_class(&mut class, credential);
    let message =
        sanitize::without_credential(&redactor.redact_string(&error.to_string()), credential);
    let completion_kwargs = sanitize::params(&context.completion_kwargs, redactor);
    let extra_kwargs = sanitize::params(&context.extra_kwargs, redactor);
    Box::new(InteractionCreateFailure {
        error,
        message,
        class,
        model: context.model.unwrap_or_default(),
        custom_llm_provider: context.provider,
        completion_kwargs,
        extra_kwargs,
    })
}
fn failure_class<Provider, Call>(
    error: &InteractionCreateError<Provider, Call>,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass
where
    Provider: ProviderFailure,
    Call: OperationFailure,
{
    match error {
        InteractionCreateError::Resolution(carried) => resolution_class(carried, context, redactor),
        InteractionCreateError::OptionalParams(carried) => {
            optional_class(carried, &context.provider)
        }
        InteractionCreateError::Affinity(carried) => field_class(
            carried.to_string(),
            "provider_affinity_header",
            &context.provider,
        ),
        InteractionCreateError::Limit(carried) => limit_class(*carried, context, redactor),
        InteractionCreateError::DuplicateArgument { field } => {
            let message = format!("{field} is a named argument and cannot be passed in kwargs");
            field_class(message, field, &context.provider)
        }
        InteractionCreateError::Client(carried) => {
            client_class(carried.as_ref(), &error.to_string(), context, redactor)
        }
        InteractionCreateError::Native(carried) => {
            native_class(error, carried.as_ref(), context, redactor)
        }
        InteractionCreateError::Bridge(carried) => bridge_class(carried, context, redactor),
        InteractionCreateError::DeadlineExceeded => timeout_class(redactor),
        InteractionCreateError::LoggingMissing
        | InteractionCreateError::Logging(_)
        | InteractionCreateError::Timeout { .. }
        | InteractionCreateError::Input(_) => value_class(&error.to_string(), context, redactor),
    }
}
