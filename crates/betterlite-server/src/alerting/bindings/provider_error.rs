use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_logging::fields::payload::StandardLoggingPayload;
use serde::Deserialize as _;
use serde::de::value::{Error as NameError, StrDeserializer};

// the litellm.exceptions classes that subclass openai.APIError; ProxyException, BudgetExceededError and the guardrail errors are plain Exceptions
#[derive(Clone, Copy, serde::Deserialize)]
enum ProviderErrorClass {
    AuthenticationError,
    NotFoundError,
    BadRequestError,
    ImageFetchError,
    VectorStoreSearchError,
    UnprocessableEntityError,
    Timeout,
    PermissionDeniedError,
    RateLimitError,
    ContextWindowExceededError,
    RejectedRequestError,
    ContentPolicyViolationError,
    ServiceUnavailableError,
    BadGatewayError,
    InternalServerError,
    APIError,
    APIConnectionError,
    APIResponseValidationError,
    JSONSchemaValidationError,
    UnsupportedParamsError,
    InvalidRequestError,
    MockException,
    LiteLLMUnknownProvider,
    MidStreamFallbackError,
}

impl ProviderErrorClass {
    // error_code is exception.code before status_code, so it is read only by the classes whose status the caller sets
    fn status(self, error_code: Option<&str>) -> Option<u16> {
        let numeric_code = error_code.and_then(|code| code.parse::<u16>().ok());
        match self {
            Self::AuthenticationError => Some(401_u16),
            Self::NotFoundError => Some(404_u16),
            Self::BadRequestError
            | Self::ImageFetchError
            | Self::VectorStoreSearchError
            | Self::ContextWindowExceededError
            | Self::RejectedRequestError
            | Self::ContentPolicyViolationError
            | Self::UnsupportedParamsError
            | Self::InvalidRequestError
            | Self::LiteLLMUnknownProvider => Some(400_u16),
            Self::UnprocessableEntityError => Some(422_u16),
            Self::PermissionDeniedError => Some(403_u16),
            Self::RateLimitError => Some(429_u16),
            Self::ServiceUnavailableError => Some(503_u16),
            Self::BadGatewayError => Some(502_u16),
            Self::InternalServerError
            | Self::APIConnectionError
            | Self::APIResponseValidationError
            | Self::JSONSchemaValidationError => Some(500_u16),
            Self::Timeout => Some(numeric_code.unwrap_or(408_u16)),
            Self::MidStreamFallbackError => Some(numeric_code.unwrap_or(503_u16)),
            Self::APIError | Self::MockException => numeric_code,
        }
    }
}

// the failed call as kwargs["exception"]: a provider APIError keeps its status, every other failure counts as no outage
pub(super) fn provider_error(payload: &StandardLoggingPayload) -> Option<ErrorClass> {
    let information = payload.error_information.as_ref()?;
    let name = information.error_class.as_ref()?.as_deref()?;
    let class = ProviderErrorClass::deserialize(StrDeserializer::<NameError>::new(name)).ok()?;
    let error_code = information.error_code.as_ref().and_then(Option::as_deref);
    let status = class.status(error_code)?;
    let context = ErrorContext {
        message: payload.error_str.clone().unwrap_or_default(),
        model: Some(payload.model.clone()),
        provider: payload.custom_llm_provider.clone(),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    Some(ErrorClass::Api(Box::new(ApiDetails { context, status })))
}
