use betterlite_error::error::ErrorClass;
use thiserror::Error;

use crate::chat_stream_fallback::usage::UsageError;
use crate::fallback_attempts::error::FallbackError;

#[derive(Debug, Error)]
pub enum ChatStreamFallbackError {
    #[error("the chat stream raised {class:?}")]
    Raised { class: ErrorClass },
    #[error(transparent)]
    Preparation(#[from] FallbackError),
    #[error(transparent)]
    Usage(#[from] UsageError),
}
