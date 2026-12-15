use std::future::Future;
use std::time::Duration;

use thiserror::Error;
use tokio::time::timeout;

#[derive(Debug, Error)]
#[error("{operation} did not finish within {deadline_seconds}s")]
pub(super) struct StoreDeadlineExceeded {
    operation: &'static str,
    deadline_seconds: f64,
}

pub(super) async fn within_deadline<Output, Work>(
    operation: &'static str,
    deadline_seconds: f64,
    work: Work,
) -> Result<Output, StoreDeadlineExceeded>
where
    Work: Future<Output = Output>,
{
    let budget = if deadline_seconds <= 0.0_f64 {
        Some(Duration::ZERO)
    } else {
        Duration::try_from_secs_f64(deadline_seconds).ok()
    };
    let Some(limit) = budget else {
        return Ok(work.await);
    };
    timeout(limit, work)
        .await
        .map_err(|_elapsed| StoreDeadlineExceeded {
            operation,
            deadline_seconds,
        })
}
