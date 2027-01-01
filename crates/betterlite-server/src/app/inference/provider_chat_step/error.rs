use betterlite_core::api::provider_chat_hooks::error::ProviderHookError;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::headers::affinity::AffinityError;
use betterlite_models::params::ParameterError;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::completion_options::error::CompletionOptionsError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProviderStepError {
    #[error("cannot read the attempt's provider parameters: {0}")]
    Params(#[from] serde_json::Error),
    #[error(transparent)]
    Affinity(#[from] AffinityError),
    #[error(transparent)]
    Control(#[from] CompletionOptionsError),
    #[error(transparent)]
    Reasoning(#[from] ParameterError),
    #[error(transparent)]
    Hooks(#[from] ProviderHookError),
}

impl ProviderStepError {
    pub(crate) fn classify(&self, model: &str) -> ErrorClass {
        match self {
            Self::Control(CompletionOptionsError::InvalidControlOption(details)) => {
                ErrorClass::BadRequest(details.clone())
            }
            Self::Reasoning(source) => ErrorClass::UnsupportedParams(Box::new(ErrorContext {
                message: source.to_string(),
                model: Some(model.to_owned()),
                provider: Some("openai".to_owned()),
                max_retries: None,
                num_retries: None,
                body_type: None,
                body_param: None,
                body_code: None,
            })),
            Self::Affinity(source) => {
                let details = ResponseDetails::for_provider(
                    format!("litellm.BadRequestError: {source}"),
                    Some(model.to_owned()),
                    "openai",
                );
                ErrorClass::BadRequest(Box::new(details))
            }
            Self::Params(_) | Self::Hooks(_) => plain_error(&self.to_string()),
        }
    }
}
