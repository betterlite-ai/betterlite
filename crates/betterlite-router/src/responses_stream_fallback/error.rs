use betterlite_error::error::ErrorClass;
use thiserror::Error;

use crate::chat_stream_fallback::usage::UsageError;
use crate::fallback_attempts::error::FallbackError;
use crate::responses_stream_fallback::continuation::ContinuationError;

#[derive(Debug, Error)]
pub enum ResponsesStreamFallbackError {
    #[error("the responses stream raised {class:?}")]
    Raised { class: ErrorClass },
    #[error(transparent)]
    Preparation(#[from] FallbackError),
    #[error(transparent)]
    Continuation(#[from] ContinuationError),
    #[error(transparent)]
    Usage(#[from] UsageError),
}
