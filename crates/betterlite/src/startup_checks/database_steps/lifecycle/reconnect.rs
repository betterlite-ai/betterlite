use std::sync::Arc;
use std::time::Duration;

use betterlite_db::auth_reconnect::lock::{ReconnectLock as _, TokioLock};
use betterlite_db::auth_reconnect::probe::writer_is_read_only;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::read_only::ReconnectControl;
use betterlite_db::db_lifecycle::{LifecycleFuture, ProxyStateSink};
use betterlite_db::postgres_store::session::PostgresStore;
use std::sync::atomic::Ordering;
use tokio::time::timeout as time_limit;

use crate::proxy_state::{ProxyState, ProxyStateVariable};

const RECONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct PostgresReconnect {
    pub(super) store: Arc<PostgresStore>,
    pub(super) availability: Arc<Availability>,
    pub(super) gate: TokioLock,
}

impl PostgresReconnect {
    async fn attempt<'borrow>(
        &'borrow self,
        reason: &'borrow str,
        timeout: Option<Duration>,
        force: bool,
    ) -> bool {
        let limit = timeout.unwrap_or(RECONNECT_TIMEOUT);
        let Some(pool) = self.store.pool.as_ref() else {
            tracing::warn!(
                "Prisma DB health watchdog reconnect failed: no database pool. reason={reason}"
            );
            return false;
        };
        let repair = async {
            let Ok(Some(_guard)) = self.gate.acquire(None).await else {
                return false;
            };
            if force || !matches!(writer_is_read_only(pool).await, Ok(false)) {
                // Discard idle sessions only. The worker heartbeat owns its active session.
                drop(pool.retain(|_client, _metrics| false));
                if !matches!(writer_is_read_only(pool).await, Ok(false)) {
                    return false;
                }
            }
            self.availability
                .writer_unavailable
                .store(false, Ordering::Relaxed);
            true
        };
        let recovered = time_limit(limit, repair).await.unwrap_or(false);
        if !recovered {
            tracing::warn!(
                "Prisma DB health watchdog could not recover a writable session. reason={reason}"
            );
        }
        recovered
    }
}

impl ReconnectControl for PostgresReconnect {
    fn reconnect<'borrow>(
        &'borrow self,
        reason: &'borrow str,
        timeout: Option<Duration>,
    ) -> LifecycleFuture<'borrow, bool> {
        Box::pin(self.attempt(reason, timeout, false))
    }

    fn force_recreate<'borrow>(
        &'borrow self,
        reason: &'borrow str,
        timeout: Option<Duration>,
    ) -> LifecycleFuture<'borrow, bool> {
        Box::pin(self.attempt(reason, timeout, true))
    }
}

impl ProxyStateSink for ProxyState {
    fn set_spend_logs_row_count(&self, row_count: i64) {
        self.set_proxy_state_variable(ProxyStateVariable::SpendLogsRowCount, row_count);
    }
}

mod tests;
