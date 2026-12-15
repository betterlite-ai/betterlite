use betterlite_core::duration::error::DurationError;
use betterlite_db::spend_flush::redis::tags::TagCommitFailure;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum JobBodyError {
    #[error("{message}")]
    Message { message: String },
    #[error("invalid cleanup duration: {source}")]
    Duration {
        #[source]
        source: DurationError,
    },
    #[error("the spend update was cancelled by shutdown")]
    Cancelled,
}

impl TagCommitFailure for JobBodyError {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}
