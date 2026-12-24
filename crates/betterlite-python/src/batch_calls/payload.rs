use betterlite_core::api::batch_provider_create::error::BatchProviderCreateError;
use betterlite_core::api::batch_provider_read::error::BatchProviderReadError;
use betterlite_core::api::batch_provider_read::http::DispatchFailure;
use serde::Serialize;

// What _completion/errors.py builds a LiteLLM exception from: the class name, the message and the status.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ErrorPayload {
    #[serde(rename = "type")]
    pub(crate) error_type: &'static str,
    pub(crate) message: String,
    pub(crate) status_code: Option<u16>,
    pub(crate) llm_provider: String,
    pub(crate) model: Option<String>,
}

pub(crate) const fn class_for_status(status: u16) -> &'static str {
    match status {
        400 => "BadRequestError",
        401 => "AuthenticationError",
        403 => "PermissionDeniedError",
        404 => "NotFoundError",
        422 => "UnprocessableEntityError",
        429 => "RateLimitError",
        500..=599 => "InternalServerError",
        _ => "APIError",
    }
}

// a failure with no status is an APIConnectionError, as openai raises for a lost connection
pub(crate) fn error_payload(
    status_code: Option<u16>,
    message: String,
    provider: &str,
    model: Option<&str>,
) -> ErrorPayload {
    ErrorPayload {
        error_type: status_code.map_or("APIConnectionError", class_for_status),
        message,
        status_code,
        llm_provider: provider.to_owned(),
        model: model.map(str::to_owned),
    }
}

pub(crate) fn create_error_payload(
    error: &BatchProviderCreateError,
    provider: &str,
    model: Option<&str>,
) -> ErrorPayload {
    let status = error.status_code();
    // LiteLLM names the provider the request asked for, or n/a when this build has no call for it
    let (target_provider, target_model) = match error {
        BatchProviderCreateError::UnsupportedProvider {
            provider: unsupported,
        } => (unsupported.as_str(), Some("n/a")),
        BatchProviderCreateError::Provider { .. }
        | BatchProviderCreateError::Limit(_)
        | BatchProviderCreateError::Secret(_) => (provider, model),
    };
    error_payload(
        Some(status),
        error.to_string(),
        target_provider,
        target_model,
    )
}
