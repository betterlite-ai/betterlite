use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::batches::records::BatchStatus;
use chrono::{DateTime, Utc};

use crate::api::executed_batch_input::row::batch_error;
use crate::api::executed_batch_input::transition::runner_lost;

use super::input::StoredBatchCall;
use super::result::BatchFromDatabaseAnswer;

pub const DATABASE_REQUIRED_MESSAGE: &str = "betterlite-executed batches need a database: set DATABASE_URL so betterlite can keep the batch and its files";

// _batch_from_database: only a live executed batch whose row went stale reaches the runner, which this build never has
pub fn batch_from_database(
    call: &StoredBatchCall,
    now: DateTime<Utc>,
) -> Result<BatchFromDatabaseAnswer, Box<ProxyException>> {
    let answer = BatchFromDatabaseAnswer {
        row: call.row.clone(),
        batch: call.batch.clone(),
    };
    let (Some(row), Some(batch)) = (&call.row, &call.batch) else {
        return Ok(answer);
    };
    if !call.executed_batch || !call.router_present {
        return Ok(answer);
    }
    let Some(updated_at) = row.updated_at else {
        return Ok(answer);
    };
    let status = match batch.status {
        BatchStatus::Validating => "validating",
        BatchStatus::Failed => "failed",
        BatchStatus::InProgress => "in_progress",
        BatchStatus::Finalizing => "finalizing",
        BatchStatus::Completed => "completed",
        BatchStatus::Expired => "expired",
        BatchStatus::Cancelling => "cancelling",
        BatchStatus::Cancelled => "cancelled",
    };
    if runner_lost(status, updated_at, now) {
        return Err(Box::new(batch_error(400, DATABASE_REQUIRED_MESSAGE)));
    }
    Ok(answer)
}
