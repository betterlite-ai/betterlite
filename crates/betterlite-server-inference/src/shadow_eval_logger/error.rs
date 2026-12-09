use betterlite_logging::spend_metadata::SpendMetadataError;
use thiserror::Error;

// A failure inside the hook names what could not be read; the hook logs it and still answers Ok
#[derive(Debug, Error)]
pub(crate) enum ShadowEvalError {
    #[error(transparent)]
    Metadata(#[from] SpendMetadataError),
    #[error("the litellm_params field must be an object")]
    LitellmParamsShape,
}
