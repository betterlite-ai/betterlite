use std::future::Future;
use std::time::{Duration, TryFromFloatSecsError};

use thiserror::Error;
use tokio::time::error::Elapsed;
use tokio::time::timeout;

mod tests;

#[derive(Debug, Error)]
pub enum StoreDeadlineError {
    #[error("{operation} did not finish within {deadline_seconds}s")]
    Exceeded {
        operation: &'static str,
        deadline_seconds: f64,
        #[source]
        source: Elapsed,
    },
    #[error("{operation} has an unrepresentable deadline of {deadline_seconds}s")]
    Unrepresentable {
        operation: &'static str,
        deadline_seconds: f64,
        #[source]
        source: TryFromFloatSecsError,
    },
}

pub fn deadline_budget(
    operation: &'static str,
    deadline_seconds: f64,
) -> Result<Duration, StoreDeadlineError> {
    if deadline_seconds <= 0.0_f64 {
        return Ok(Duration::ZERO);
    }
    Duration::try_from_secs_f64(deadline_seconds).map_err(|source| {
        StoreDeadlineError::Unrepresentable {
            operation,
            deadline_seconds,
            source,
        }
    })
}

pub async fn within_deadline<Output, Work>(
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
        .map_err(|source| StoreDeadlineError::Exceeded {
            operation,
            deadline_seconds,
            source,
        })
}
