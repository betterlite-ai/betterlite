use std::sync::Arc;
use std::time::Duration;

use betterlite_db::auth_reconnect::probe::writer_select_one;
use betterlite_db::db_lifecycle::health::HealthFailure;
use betterlite_db::db_lifecycle::read_only::ReconnectControl;
use betterlite_db::db_lifecycle::{HealthFailureReporter, LifecycleFuture, ProxyStateSink};
use betterlite_db::postgres_store::session::PostgresStore;
use tokio::time::timeout as time_limit;

use crate::proxy_state::{ProxyState, ProxyStateVariable};

const RECONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct PostgresReconnect {
    pub(super) store: Arc<PostgresStore>,
}

pub(super) struct LoggingReporter;

impl PostgresReconnect {
    async fn attempt<'borrow>(
        &'borrow self,
        reason: &'borrow str,
        timeout: Option<Duration>,
    ) -> bool {
        let limit = timeout.unwrap_or(RECONNECT_TIMEOUT);
        let Some(pool) = self.store.pool.as_ref() else {
            tracing::warn!(
                "Prisma DB health watchdog reconnect failed: no database pool. reason={reason}"
            );
            return false;
        };
        match time_limit(limit, writer_select_one(pool)).await {
            Ok(Ok(())) => {
                tracing::info!(
                    "Prisma DB health watchdog reconnected the database writer. reason={reason}"
                );
                true
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    "Prisma DB health watchdog reconnect failed. reason={reason}: {error}"
                );
                false
            }
            Err(_elapsed) => {
                tracing::warn!("Prisma DB health watchdog reconnect timed out. reason={reason}");
                false
            }
        }
    }
}

impl ReconnectControl for PostgresReconnect {
    fn reconnect<'borrow>(
        &'borrow self,
        reason: &'borrow str,
        timeout: Option<Duration>,
    ) -> LifecycleFuture<'borrow, bool> {
        Box::pin(self.attempt(reason, timeout))
    }

    fn force_recreate<'borrow>(
        &'borrow self,
        reason: &'borrow str,
        timeout: Option<Duration>,
    ) -> LifecycleFuture<'borrow, bool> {
        Box::pin(self.attempt(reason, timeout))
    }
}

impl HealthFailureReporter for LoggingReporter {
    fn report(&self, failure: HealthFailure) -> LifecycleFuture<'_, ()> {
        Box::pin(async move {
            tracing::error!("LiteLLM Prisma Client Exception: {}", failure.message);
        })
    }
}

impl ProxyStateSink for ProxyState {
    fn set_spend_logs_row_count(&self, row_count: i64) {
        self.set_proxy_state_variable(ProxyStateVariable::SpendLogsRowCount, row_count);
    }
}

#[cfg(test)]
mod tests;
