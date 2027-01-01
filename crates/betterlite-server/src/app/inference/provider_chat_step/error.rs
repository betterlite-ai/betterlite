use betterlite_core::api::provider_chat_hooks::error::ProviderHookError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProviderStepError {
    #[error("cannot read the attempt's mock and drop params: {0}")]
    Params(#[from] serde_json::Error),
    #[error(transparent)]
    Hooks(#[from] ProviderHookError),
}
