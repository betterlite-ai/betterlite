use betterlite_core::api::provider_chat_hooks::error::ProviderHookError;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::headers::affinity::AffinityError;
use betterlite_sdk::call_wrapper::error::plain_error;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProviderStepError {
    #[error("cannot read the attempt's provider parameters: {0}")]
    Params(#[from] serde_json::Error),
    #[error(transparent)]
    Affinity(#[from] AffinityError),
    #[error(transparent)]
    Hooks(#[from] ProviderHookError),
}

impl ProviderStepError {
    pub(crate) fn classify(&self, model: &str) -> ErrorClass {
        match self {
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
