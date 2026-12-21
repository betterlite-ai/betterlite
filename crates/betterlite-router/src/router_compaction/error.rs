use std::sync::Arc;

use betterlite_anthropic::native_compaction::error::NativeCompactionError;
use betterlite_logging::logging_privacy::CallbackMetadataError;
use thiserror::Error;
use tokio::time::error::Elapsed;

use crate::compaction_executor::CompactionExecutorError;
use crate::compaction_history::error::CompactionError;
use crate::static_eligibility::tokens::ContextWindowExceeded;

// what the one summary task of a call ends with; every attempt that reuses the task sees the same failure
#[derive(Debug, Error)]
pub enum SummaryError<PortError> {
    // LiteLLM's loopback executor raises BadRequestError for a failed child request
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
    // _reject's BadRequestError, _unavailable's ContextWindowExceededError, or the Responses transform's own exception
    #[error(transparent)]
    Compaction(#[from] CompactionError),
    // the client-managed admission check: Router._pre_call_checks raises ContextWindowExceededError
    #[error(transparent)]
    Admission(#[from] ContextWindowExceeded),
    #[error("the compaction token count failed: {0}")]
    Count(#[source] PortError),
    #[error(transparent)]
    Summary(Arc<SummaryError<PortError>>),
    // the parent's metadata or privacy fields are of the wrong shape, a plain exception in LiteLLM
    #[error(transparent)]
    Privacy(#[from] CallbackMetadataError),
}
