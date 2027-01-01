use betterlite_core::api::provider_chat_hooks::error::ProviderHookError;
use betterlite_models::headers::affinity::AffinityError;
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
