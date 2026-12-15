use std::future::Future;
use std::time::Duration;

use betterlite_db::spend_retention::batches::deadline::MAX_TIMEOUT_MS;
use thiserror::Error;
use tokio::time::timeout;

#[derive(Debug, Error)]
pub(super) enum StoreDeadlineError {
    #[error("{operation} did not finish within {deadline_seconds}s")]
    Exceeded {
        operation: &'static str,
        deadline_seconds: f64,
    },
    #[error("{operation} has an unrepresentable deadline of {deadline_seconds}s")]
    Unrepresentable {
        operation: &'static str,
        deadline_seconds: f64,
    },
}

pub(super) fn deadline_budget(
    operation: &'static str,
    deadline_seconds: f64,
) -> Result<Duration, StoreDeadlineError> {
    if deadline_seconds <= 0.0_f64 {
        return Ok(Duration::ZERO);
    }
    Duration::try_from_secs_f64(deadline_seconds).map_err(|_error| {
        StoreDeadlineError::Unrepresentable {
            operation,
            deadline_seconds,
        }
    })
}

pub(super) async fn within_deadline<Output, Work>(
    operation: &'static str,
    deadline_seconds: f64,
    work: Work,
) -> Result<Output, StoreDeadlineError>
where
    Work: Future<Output = Output>,
{
    let limit = deadline_budget(operation, deadline_seconds)?;
    timeout(limit, work)
        .await
        .map_err(|_elapsed| StoreDeadlineError::Exceeded {
            operation,
            deadline_seconds,
        })
}

pub(super) fn statement_timeout_millis(limit: Duration) -> u32 {
    let ceiling = u128::from(MAX_TIMEOUT_MS);
    let millis = limit.as_millis().clamp(1_u128, ceiling);
    u32::try_from(millis).unwrap_or(MAX_TIMEOUT_MS)
}
