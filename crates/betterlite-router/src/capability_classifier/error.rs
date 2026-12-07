use betterlite_logging::logging_privacy::CallbackMetadataError;
use thiserror::Error;

use crate::capability_forecast::error::ForecastError;
use crate::classifier_context::error::ClassifierContextError;
use crate::classifier_message_text::error::ClassifierTextError;
use crate::classifier_verdict::error::ClassifierVerdictError;

#[derive(Debug, Error)]
pub enum CapabilityError {
    #[error("classifier_llm_config is not set")]
    MissingClassifierConfig,
    #[error("{tier:?} is not a built-in tier")]
    UnknownTier { tier: String },
    #[error("the capability forecast is unusable: {0}")]
    Forecast(#[from] ForecastError),
    #[error("the classifier context cannot be built: {0}")]
    Context(#[from] ClassifierContextError),
    #[error("the classifier message text is unusable: {0}")]
    Text(#[from] ClassifierTextError),
    #[error("the classifier call metadata is invalid: {0}")]
    Metadata(#[from] CallbackMetadataError),
    #[error("the classifier request metadata is unusable: {0}")]
    RequestKwargs(#[from] ClassifierVerdictError),
    #[error("the classifier call body cannot be written: {0}")]
    Wire(#[from] serde_json::Error),
    #[error("the capability classifier call was cancelled")]
    Cancelled,
}
