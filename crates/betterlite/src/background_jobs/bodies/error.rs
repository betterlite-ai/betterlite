use betterlite_core::duration::error::DurationError;
use betterlite_db::spend_flush::redis::tags::TagCommitFailure;
use thiserror::Error;

use crate::background_jobs::adapters::spend_flush::SpendFlushError;

#[derive(Debug, Error)]
pub enum JobBodyError {
    #[error("{message}")]
    Message { message: String },
    #[error(transparent)]
    Duration(#[from] DurationError),
    #[error("the spend update was cancelled by shutdown")]
    Cancelled,
    #[error("the spend flush pass failed")]
    SpendFlush(#[source] SpendFlushError),
}

impl TagCommitFailure for JobBodyError {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}
