use std::collections::BTreeMap;

use betterlite_config::env_integer::timeout::TimeoutError;
use betterlite_config::loader::ConfigError;
use betterlite_core::api::responses_compact_call::error::CompactResponsesError;
use betterlite_core::api::responses_lifecycle_call::error::LifecycleFailure;
use betterlite_core::api::responses_lifecycle_write::error::ResponsesLifecycleWriteError;
use betterlite_env::EnvError;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::Redactor;
use pyo3::PyErr;
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyRuntimeError, PyValueError};
use serde::Serialize;

use super::convert::ConvertError;

create_exception!(betterlite_native, NativeResponseLifecycleError, PyException);

// One lifecycle session could not be built from its settings text.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionError {
    #[error("the settings are not a JSON object: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
    #[error("the openai credentials could not be read: {0}")]
    Settings(#[from] ConfigError),
    #[error("the proxy settings could not be read: {0}")]
    Proxy(#[from] EnvError),
    #[error("the request timeout could not be read: {0}")]
    Timeout(#[from] TimeoutError),
    #[error(transparent)]
    Redaction(#[from] RedactionError),
}

impl From<SessionError> for PyErr {
    #[cfg_attr(test, mutants::skip)]
    fn from(error: SessionError) -> Self {
        match &error {
            SessionError::Json { .. } => PyValueError::new_err(error.to_string()),
            SessionError::Settings(_)
            | SessionError::Proxy(_)
            | SessionError::Timeout(_)
            | SessionError::Redaction(_) => PyRuntimeError::new_err(error.to_string()),
        }
    }
}

// Everything one native lifecycle call can fail with, before it becomes the exception Python raises.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Failure {
    #[error("{}", .failure.message)]
    Read {
        failure: Box<LifecycleFailure>,
        provider: String,
    },
    #[error(transparent)]
    Write(Box<ResponsesLifecycleWriteError>),
    #[error("{error}")]
    Compact {
        error: Box<CompactResponsesError>,
        provider: String,
        model: String,
    },
    #[error(transparent)]
    Convert(#[from] ConvertError),
    #[error(transparent)]
    Logging(#[from] LoggingStateError),
    #[error(transparent)]
    Redaction(#[from] RedactionError),
    #[error("the response is not valid JSON: {source}")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
}

impl From<ResponsesLifecycleWriteError> for Failure {
    // A write failure carries the provider exception, so it stays boxed inside the result.
    #[cfg_attr(test, mutants::skip)]
    fn from(error: ResponsesLifecycleWriteError) -> Self {
        Self::Write(Box::new(error))
    }
}

impl Failure {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn payload(&self, redactor: &Redactor) -> ErrorPayload {
        match self {
            Self::Read { failure, provider } => ErrorPayload::from_read(failure, provider),
            Self::Write(error) => ErrorPayload::from_write(error, redactor),
            Self::Compact {
                error,
                provider,
                model,
            } => ErrorPayload::from_compact(error, provider, model, redactor),
            Self::Convert(error) => {
                ErrorPayload::from_message("ValueError", error.to_string(), 400, "", "")
            }
            Self::Logging(error) => {
                ErrorPayload::from_message("APIConnectionError", error.to_string(), 500, "", "")
            }
            Self::Redaction(error) => {
                ErrorPayload::from_message("APIError", error.to_string(), 500, "", "")
            }
            Self::Encode { source } => {
                ErrorPayload::from_message("APIError", source.to_string(), 500, "", "")
            }
        }
    }
}

// The JSON text a NativeResponseLifecycleError carries: the exception class and the fields its Python constructor keeps.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn native_error(failure: &Failure, redactor: &Redactor) -> PyErr {
    match serde_json::to_string(&failure.payload(redactor)) {
        Ok(text) => NativeResponseLifecycleError::new_err(text),
        Err(error) => PyRuntimeError::new_err(error.to_string()),
    }
}

// The JSON text a NativeResponseLifecycleError carries, in the keys B5659 lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ErrorPayload {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) message: String,
    pub(crate) status_code: Option<u16>,
    pub(crate) llm_provider: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) headers: BTreeMap<String, String>,
}

impl ErrorPayload {
    fn from_read(failure: &LifecycleFailure, provider: &str) -> Self {
        Self {
            kind: failure.class,
            message: failure.message.clone(),
            status_code: Some(failure.status),
            llm_provider: (!provider.is_empty()).then(|| provider.to_owned()),
            model: None,
            headers: BTreeMap::new(),
        }
    }

    fn from_write(error: &ResponsesLifecycleWriteError, redactor: &Redactor) -> Self {
        let class = error.error_class(redactor);
        Self {
            kind: sdk_class(&class),
            message: class_message(&class),
            status_code: Some(class.metadata().status_code),
            llm_provider: (!error.provider.is_empty()).then(|| error.provider.clone()),
            model: None,
            headers: BTreeMap::new(),
        }
    }

    fn from_compact(
        error: &CompactResponsesError,
        provider: &str,
        model: &str,
        redactor: &Redactor,
    ) -> Self {
        let failure = error.sdk_failure(provider, model, redactor);
        Self {
            kind: failure.class,
            message: failure.message,
            status_code: Some(failure.status),
            llm_provider: (!provider.is_empty()).then(|| provider.to_owned()),
            model: (!model.is_empty()).then(|| model.to_owned()),
            headers: BTreeMap::new(),
        }
    }

    fn from_message(
        class: &'static str,
        message: String,
        status_code: u16,
        provider: &str,
        model: &str,
    ) -> Self {
        Self {
            kind: class,
            message,
            status_code: Some(status_code),
            llm_provider: (!provider.is_empty()).then(|| provider.to_owned()),
            model: (!model.is_empty()).then(|| model.to_owned()),
            headers: BTreeMap::new(),
        }
    }
}

// exception_type's exception names, as _completion/errors.py's table spells them.
#[cfg_attr(test, mutants::skip)]
const fn sdk_class(class: &ErrorClass) -> &'static str {
    match class {
        ErrorClass::Authentication(_) => "AuthenticationError",
        ErrorClass::NotFound(_) => "NotFoundError",
        ErrorClass::PermissionDenied(_) => "PermissionDeniedError",
        ErrorClass::BadRequest(_) => "BadRequestError",
        ErrorClass::UnprocessableEntity(_) => "UnprocessableEntityError",
        ErrorClass::Timeout(_) => "Timeout",
        ErrorClass::RateLimit(_) => "RateLimitError",
        ErrorClass::BudgetExceeded(_) => "BudgetExceededError",
        ErrorClass::ContextWindowExceeded(_) => "ContextWindowExceededError",
        ErrorClass::ContentPolicyViolation(_) => "ContentPolicyViolationError",
        ErrorClass::ServiceUnavailable(_) => "ServiceUnavailableError",
        ErrorClass::BadGateway(_) => "BadGatewayError",
        ErrorClass::InternalServer(_) => "InternalServerError",
        ErrorClass::ApiConnection(_) => "APIConnectionError",
        ErrorClass::ApiResponseValidation(_) => "APIResponseValidationError",
        ErrorClass::JsonSchemaValidation(_) => "JSONSchemaValidationError",
        ErrorClass::UnsupportedParams(_) => "UnsupportedParamsError",
        ErrorClass::GuardrailRaised(_) => "GuardrailRaisedException",
        ErrorClass::MidStreamFallback(_) => "MidStreamFallbackError",
        ErrorClass::Api(_) | ErrorClass::Unclassified(_) => "APIError",
    }
}
