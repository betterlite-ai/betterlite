use std::sync::Arc;

use betterlite_anthropic::native_compaction::error::NativeCompactionError;
use betterlite_logging::logging_privacy::CallbackMetadataError;
use thiserror::Error;
use tokio::time::error::Elapsed;

use crate::compaction_executor::CompactionExecutorError;
use crate::compaction_history::error::{CompactionError, ErrorKind};
use crate::static_eligibility::tokens::ContextWindowExceeded;

// _reject, _unavailable and the plain payload errors
#[must_use]
pub fn refusal(kind: ErrorKind, model: &str, reason: &str) -> CompactionError {
    CompactionError {
        kind,
        model: model.to_owned(),
        reason: reason.to_owned(),
        source: None,
    }
}

#[derive(Debug, Error)]
pub enum SummaryError<PortError> {
    #[error(transparent)]
    Executor(#[from] CompactionExecutorError),
    #[error("the compaction summary call failed: {0}")]
    Dispatch(#[source] PortError),
    #[error("the compaction summary call timed out")]
    Timeout(#[source] Elapsed),
    #[error(transparent)]
    Response(#[from] NativeCompactionError),
    #[error(transparent)]
    Incomplete(CompactionError),
}

#[derive(Debug, Error)]
pub enum RouterCompactionError<PortError> {
    #[error(transparent)]
    Compaction(#[from] CompactionError),
    #[error(transparent)]
    Admission(#[from] ContextWindowExceeded),
    #[error("the compaction token count failed: {0}")]
    Count(#[source] PortError),
    #[error(transparent)]
    Summary(Arc<SummaryError<PortError>>),
    #[error(transparent)]
    Privacy(#[from] CallbackMetadataError),
}
