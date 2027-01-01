use betterlite_context::non_default_params::error::NonDefaultParamsError;
use betterlite_core::api::provider_chat_hooks::error::ProviderHookError;
use betterlite_core::api::responses_parameters::error::ResponsesParametersError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProviderStepError {
    #[error("cannot read the attempt's provider parameters: {0}")]
    Params(#[from] serde_json::Error),
    #[error(transparent)]
    OptionalParams(#[from] NonDefaultParamsError),
    #[error(transparent)]
    DropPath(#[from] ResponsesParametersError),
    #[error(transparent)]
    Hooks(#[from] ProviderHookError),
}
