use std::convert::Infallible;

use betterlite_core::duration::error::DurationError;
use betterlite_db::spend_flush::redis::tags::TagCommitFailure;
use betterlite_db::spend_log_storage::postgres::SpendLogStoreError;
use betterlite_db::spend_log_storage::rows::writer::FlushError;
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
    #[error("the spend logs pass could not write its logs")]
    SpendLogs(#[source] FlushError<SpendLogStoreError, Infallible>),
}

impl TagCommitFailure for JobBodyError {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}
