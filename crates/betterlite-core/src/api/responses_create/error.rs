use betterlite_auth::resolved_key::auth::AuthError;
use std::error::Error as StdError;
use std::io;

use crate::api::assistant_records::error::class_name;
use crate::api::response_id_traversal::response_id::ResponseRewriteError;
use crate::api::responses_chat_call::error::AsyncCallError;
use crate::api::responses_compact_call::error::CompactFailure;
use crate::api::responses_create_http::error::CreateError as HttpCreateError;
use crate::api::responses_create_http::error::ParamError as HttpParamError;
use crate::api::responses_mcp_discovery::error::{
    DiscoveryPrepError, ResponsesMcpDiscoveryError as DiscoveryError,
};
use crate::api::responses_mcp_dispatch::error::DispatchError;
use crate::api::responses_mcp_stream_loop::error::LoopError;
use crate::api::responses_parameters::error::{
    ResponsesParametersError, UNSUPPORTED_PARAMS_STATUS,
};
use crate::api::responses_provider_selection::error::compatibility_failure;
use crate::api::responses_provider_selection::file_ids::FileMappingError;
use crate::api::responses_provider_selection::prompting::PromptError;
use crate::api::responses_provider_selection::provider_config::CompatibilityFailure;
use crate::api::responses_session_history::error::SessionHistoryError;
use betterlite_config::env_integer::timeout::TimeoutError;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_models::headers::affinity::AffinityError;
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::secret::Redactor;
use thiserror::Error;
#[derive(Debug, Error)]
#[error("{message}")]
pub struct InterceptionError {
    pub message: String,
    pub source: Option<Box<InterceptionCause>>,
}

#[derive(Debug, Error)]
pub enum InterceptionCause {
    #[error("{0}")]
    Input(#[from] ResponseRewriteError),
    #[error("{0}")]
    Auth(#[from] AuthError),
    #[error("{0}")]
    Preparation(#[from] DiscoveryPrepError),
    #[error("{0}")]
    Stream(#[from] LoopError),
    #[error("{0}")]
    Discovery(#[source] DiscoveryError<io::Error>, Option<String>),
    #[error("the second gateway tool listing failed")]
    Refetch(#[source] InterceptionError),
    #[error("{0}")]
    Dispatch(#[source] io::Error),
}

impl<C, F> From<DispatchError<C, F, InterceptionError>> for InterceptionCause
where
    C: StdError + Send + Sync + 'static,
    F: StdError + Send + Sync + 'static,
{
    fn from(error: DispatchError<C, F, InterceptionError>) -> Self {
        if let DispatchError::Refetch(source) = error {
            Self::Refetch(source)
        } else {
            Self::Dispatch(io::Error::other(error))
        }
    }
}

impl InterceptionError {
    pub(crate) fn caused_by<E>(error: E) -> Self
    where
        InterceptionCause: From<E>,
    {
        let cause = InterceptionCause::from(error);
        Self {
            message: cause.to_string(),
            source: Some(Box::new(cause)),
        }
    }
    pub(crate) fn discovery<E>(error: DiscoveryError<E>, denied: fn(&E) -> Option<String>) -> Self
    where
        E: StdError + Send + Sync + 'static,
    {
        let wrap = |source: E, kind: fn(io::Error) -> DiscoveryError<io::Error>| {
            let detail = denied(&source);
            InterceptionCause::Discovery(kind(io::Error::other(source)), detail)
        };
        Self::caused_by(match error {
            DiscoveryError::Listing(source) => wrap(source, DiscoveryError::Listing),
            DiscoveryError::AllowedServers(source) => wrap(source, DiscoveryError::AllowedServers),
            DiscoveryError::Preparation(source) => InterceptionCause::Preparation(source),
        })
    }
    #[must_use]
    pub fn discovery_denial(&self) -> Option<&str> {
        use InterceptionCause::{Auth, Discovery, Dispatch, Input, Preparation, Refetch, Stream};
        match self.source.as_deref()? {
            Discovery(_, detail) => detail.as_deref(),
            Refetch(error) => error.discovery_denial(),
            Input(_) | Auth(_) | Preparation(_) | Stream(_) | Dispatch(_) => None,
        }
    }
}
#[derive(Debug, Error)]
#[error("{message}")]
pub struct BridgeError {
    pub message: String,
    // a LiteLLM exception the bridge raised, such as the session's BadRequestError; exception_type passes it unchanged
    pub class: Option<ErrorClass>,
}

// the async bridge hands the session's BadRequestError on unchanged, and every other failure as its text
impl<Source, Cold> From<AsyncCallError<Source, Cold>> for BridgeError
where
    Source: StdError + 'static,
    Cold: StdError + 'static,
{
    fn from(error: AsyncCallError<Source, Cold>) -> Self {
        let message = error.to_string();
        let class = if let AsyncCallError::Session(SessionHistoryError::NoMessages(raised)) = error
        {
            Some(raised)
        } else {
            None
        };
        Self { message, class }
    }
}

#[derive(Debug, Error)]
pub enum CreateError {
    #[error(transparent)]
    Resolution(#[from] ResolutionError),
    #[error(transparent)]
    Prompt(#[from] PromptError),
    #[error(transparent)]
    Param(#[from] ResponsesParametersError),
    #[error(transparent)]
    Params(#[from] HttpParamError),
    #[error(transparent)]
    Affinity(#[from] AffinityError),
    #[error(transparent)]
    FileMapping(#[from] FileMappingError),
    #[error(transparent)]
    Timeout(#[from] TimeoutError),
    #[error(transparent)]
    Logging(#[from] LoggingStateError),
    #[error(transparent)]
    Request(#[from] HttpCreateError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error(transparent)]
    Interception(#[from] InterceptionError),
    #[error(transparent)]
    Bridge(#[from] BridgeError),
    #[error("Encrypted task classification requires a compatible native Responses deployment")]
    Compatibility(CompatibilityFailure),
    #[error("custom_llm_provider is required but passed as None")]
    MissingProvider,
    #[error("RESPONSES is not supported for {provider}")]
    Unsupported { provider: String },
    #[error("the timeout {seconds} is not a duration")]
    InvalidTimeout { seconds: f64 },
    #[error("{field} must be {expected}")]
    Field {
        field: &'static str,
        expected: &'static str,
    },
    #[error(transparent)]
    Encode(#[from] serde_json::Error),
}
pub type CreateFailure = CompactFailure;
impl CreateError {
    #[must_use]
    pub fn sdk_failure(&self, provider: &str, model: &str, redactor: &Redactor) -> CreateFailure {
        if let Self::Param(ResponsesParametersError::UnsupportedParams { .. }) = self {
            return CreateFailure {
                class: "UnsupportedParamsError",
                status: UNSUPPORTED_PARAMS_STATUS,
                kind: None,
                param: None,
                code: None,
                message: redactor.redact_string(&self.to_string()),
            };
        }
        let class = self.error_class(provider, model, redactor);
        CreateFailure {
            class: class_name(&class),
            status: class.metadata().status_code,
            kind: None,
            param: None,
            code: None,
            message: redactor.redact_string(&class_message(&class)),
        }
    }
    #[must_use]
    pub fn error_class(&self, provider: &str, model: &str, redactor: &Redactor) -> ErrorClass {
        if let Self::Bridge(BridgeError {
            class: Some(class), ..
        }) = self
        {
            return class.clone();
        }
        if let Self::Compatibility(failure) = self {
            return compatibility_failure(*failure, model, Some(provider), redactor);
        }
        if let Self::Affinity(error) = self {
            return affinity_class(error, provider, model);
        }
        let (error_str, status) = if let Self::Request(HttpCreateError::Provider(error)) = self {
            (error.message.clone(), Some(error.status_code))
        } else {
            (self.to_string(), None)
        };
        let synthesized = matches!(
            self,
            Self::Request(HttpCreateError::Provider(error)) if error.status_code_is_synthesized
        );
        let exception = RawException {
            model: model.to_owned(),
            custom_llm_provider: provider.to_owned(),
            error_str: error_str.clone(),
            status_code: status,
            status_code_is_synthesized: synthesized,
            message: Some(error_str),
            body: None,
            exception_type: String::new(),
        };
        dispatch(&DispatchInput::Raw(Box::new(exception)), redactor)
    }
}

// the affinity header check raises LiteLLM's BadRequestError with its 400
fn affinity_class(error: &AffinityError, provider: &str, model: &str) -> ErrorClass {
    let context = ErrorContext {
        message: format!("litellm.BadRequestError: {error}"),
        model: Some(model.to_owned()),
        provider: Some(provider.to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    ErrorClass::BadRequest(Box::new(ResponseDetails::with_status(context, Some(400))))
}
