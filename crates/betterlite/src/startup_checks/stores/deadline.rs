use std::future::Future;
use std::time::{Duration, TryFromFloatSecsError};

use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_db::spend_retention::batches::deadline::MAX_TIMEOUT_MS;
use deadpool_postgres::{Client, Transaction};
use thiserror::Error;
use tokio::time::error::Elapsed;
use tokio::time::timeout;

#[derive(Debug, Error)]
pub(super) enum StoreDeadlineError {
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

pub(super) fn deadline_budget(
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
        .map_err(|source| StoreDeadlineError::Exceeded {
            operation,
            deadline_seconds,
            source,
        })
}

pub(super) fn statement_timeout_millis(limit: Duration) -> u32 {
    let ceiling = u128::from(MAX_TIMEOUT_MS);
    let millis = limit.as_millis().clamp(1_u128, ceiling);
    u32::try_from(millis).unwrap_or(MAX_TIMEOUT_MS)
}

pub(super) async fn begin_write<'client>(
    client: &'client mut Client,
    operation: &'static str,
    deadline_seconds: f64,
) -> Result<Transaction<'client>, PortError> {
    let limit = deadline_budget(operation, deadline_seconds).map_err(PortError::from_error)?;
    let timeout_ms = statement_timeout_millis(limit);
    let transaction = client.transaction().await.map_err(PortError::from_error)?;
    let timeout = format!("{timeout_ms}ms");
    transaction
        .query_one(
            "SELECT \
                set_config('statement_timeout', CASE \
                    WHEN current_setting('statement_timeout')::interval = interval '0' \
                      OR current_setting('statement_timeout')::interval > $1::text::interval \
                    THEN $1 ELSE current_setting('statement_timeout') END, true), \
                set_config('lock_timeout', CASE \
                    WHEN current_setting('lock_timeout')::interval = interval '0' \
                      OR current_setting('lock_timeout')::interval > $1::text::interval \
                    THEN $1 ELSE current_setting('lock_timeout') END, true)",
            &[&timeout],
        )
        .await
        .map_err(PortError::from_error)?;
    Ok(transaction)
}
