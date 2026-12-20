use betterlite_logging::logging_privacy::CallbackMetadataError;
use thiserror::Error;

use crate::classifier_context::error::ClassifierContextError;
use crate::classifier_message_text::error::ClassifierTextError;
use crate::classifier_verdict::error::ClassifierVerdictError;
use crate::complexity_scoring::error::ScoringError;
use crate::complexity_turn_overrides::error::TurnOverrideError;

#[derive(Debug, Error)]
pub enum ClassifierError {
    #[error("classifier_llm_config is not set")]
    MissingClassifierConfig,
    #[error("the classifier call was cancelled")]
    Cancelled,
    #[error("the classifier verdict is unusable: {0}")]
    Verdict(#[from] ClassifierVerdictError),
    #[error("the classifier context cannot be built: {0}")]
    Context(#[from] ClassifierContextError),
    #[error("the classifier message text is unusable: {0}")]
    Text(#[from] ClassifierTextError),
    #[error("the local scorer is unusable: {0}")]
    Scoring(#[from] ScoringError),
    #[error("the classifier tier is not active: {0}")]
    Tier(#[from] TurnOverrideError),
    #[error("the classifier call metadata is invalid: {0}")]
    Metadata(#[from] CallbackMetadataError),
    #[error("the classifier call body cannot be written: {0}")]
    Wire(#[from] serde_json::Error),
}
