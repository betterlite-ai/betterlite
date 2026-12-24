use betterlite_db::postgres_store::errors::DbError;
use thiserror::Error;

use crate::workflow_events::store::WriteError;
use crate::workflow_runs::store::StoreError;

#[derive(Debug, Error)]
pub(super) enum WorkflowTableError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("a workflow statement failed: {0}")]
    Query(#[from] tokio_postgres::Error),
    #[error("a workflow row is not valid JSON")]
    Row(#[source] serde_json::Error),
    #[error("the workflow statement returned no row")]
    MissingRow,
    #[error("a concurrent append already took this sequence number")]
    SequenceTaken(#[source] tokio_postgres::Error),
}

// B3159's port carries a message, so the adapter error is rendered once here
impl From<WorkflowTableError> for StoreError {
    fn from(error: WorkflowTableError) -> Self {
        Self::Failed {
            message: error.to_string(),
        }
    }
}

// B3160's retry loop asks for a fresh sequence number only on SequenceTaken
impl From<WorkflowTableError> for WriteError {
    fn from(error: WorkflowTableError) -> Self {
        match error {
            WorkflowTableError::SequenceTaken(_) => Self::SequenceTaken,
            other @ (WorkflowTableError::Database(_)
            | WorkflowTableError::Query(_)
            | WorkflowTableError::Row(_)
            | WorkflowTableError::MissingRow) => Self::Store(StoreError::from(other)),
        }
    }
}
