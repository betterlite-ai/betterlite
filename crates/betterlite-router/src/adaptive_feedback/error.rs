use thiserror::Error;

use crate::adaptive_classification::error::AdaptiveClassificationError;
use crate::feedback_math::FeedbackMathError;
use crate::feedback_signals::error::SignalError;

#[derive(Debug, Error)]
pub enum FeedbackError {
    #[error("the adaptive feedback classifier failed to build: {0}")]
    Classifier(#[from] AdaptiveClassificationError),
    #[error("the adaptive feedback detector failed to build: {0}")]
    Detector(#[from] SignalError),
    #[error("the adaptive feedback posterior delta is invalid: {0}")]
    Math(#[from] FeedbackMathError),
}
