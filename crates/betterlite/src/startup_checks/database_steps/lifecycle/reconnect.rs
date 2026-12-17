use super::LifecycleDatabaseError;
use super::postgres::{PostgresLifecycle, probe_reader, report_reader_failure};
use crate::proxy_state::{ProxyState, ProxyStateVariable};
use betterlite_db::auth_reconnect::clock::ReconnectClock;
use betterlite_db::auth_reconnect::engine::{EngineState, ReconnectEngine};
use betterlite_db::auth_reconnect::lock::ReconnectLock;
use betterlite_db::auth_reconnect::policy::AuthReconnect;
use betterlite_db::auth_reconnect::probe::writer_is_read_only as read_only_probe;
use betterlite_db::auth_reconnect::request::ReconnectRequest;
use betterlite_db::database_refresh::generation::Observation;
use betterlite_db::database_refresh::handle::PoolFuture;
use betterlite_db::database_refresh::native_recreate::NativePoolRecreate as _;
use betterlite_db::database_replica::lifecycle::recreate_after_writer;
use betterlite_db::db_lifecycle::read_only::ReconnectControl;
use betterlite_db::db_lifecycle::{LifecycleDatabase as _, LifecycleFuture, ProxyStateSink};
use betterlite_db::postgres_store::session::PostgresStore;
use secrecy::SecretString;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
pub(super) struct DirectGate;
impl ReconnectLock for DirectGate {
    type Error = Infallible;
    type Hold = ();
    fn acquire(&self, _limit: Option<Duration>) -> PoolFuture<'_, Option<Self::Hold>, Self::Error> {
        Box::pin(async { Ok(Some(())) })
    }
}
pub(super) struct PostgresReconnect {
    pub(super) policy: AuthReconnect<PostgresLifecycle, Arc<dyn ReconnectClock>, DirectGate>,
    pub(super) url: Option<SecretString>,
}
impl PostgresReconnect {
    async fn attempt(&self, reason: &str, timeout: Option<Duration>, force_recreate: bool) -> bool {
        let request = ReconnectRequest {
            reason,
            timeout,
            force: false,
            force_recreate,
            lock_timeout: timeout,
            database_url: self.url.as_ref(),
        };
        self.policy.attempt_db_reconnect(&request, None).await
    }
}
impl ReconnectEngine for PostgresLifecycle {
    type Handle = PostgresStore;
    type Error = LifecycleDatabaseError;
    fn writer(&self) -> Observation<Self::Handle> {
        Observation {
            generation: self.serving_pool.observe().generation,
            handle: Some(Arc::clone(&self.store)),
            connected: !self.writer_unavailable(),
        }
    }
    fn read_target(&self) -> Observation<Self::Handle> {
        let target = self.probe_target();
        let mut observed = target.writer();
        if !Arc::ptr_eq(&self.store, &target.store) {
            observed.connected = true;
        }
        observed
    }
    fn engine_state(&self) -> EngineState {
        EngineState::Unknown
    }
    fn recreate(
        &self,
        _url: &SecretString,
        expected_generation: Option<u64>,
    ) -> PoolFuture<'_, bool, Self::Error> {
        Box::pin(async move {
            if !self.repair_writer(expected_generation).await? {
                return Ok(false);
            }
            self.mark_writer_recovered();
            // recreate_prisma_client recreates the reader right after the writer
            if let Some(refresh) = &self.reader_refresh {
                recreate_after_writer(&self.availability, refresh.recreate()).await;
                return Ok(true);
            }
            let generation = self.reader_generation.as_deref();
            let reader = self.reader.as_deref();
            if let Some(error) = probe_reader(reader, generation, &self.availability).await {
                report_reader_failure(&error);
            }
            Ok(true)
        })
    }
    fn writer_read_only(&self) -> PoolFuture<'_, bool, Self::Error> {
        Box::pin(async move {
            read_only_probe(self.serving_pool.observe().pool)
                .await
                .map_err(LifecycleDatabaseError::from)
        })
    }
    fn writer_select_one(&self) -> PoolFuture<'_, (), Self::Error> {
        Box::pin(async move { self.writer_select(self.serving_pool.observe().pool).await })
    }
    fn mark_writer_recovered(&self) {
        self.availability
            .writer_unavailable
            .store(false, Ordering::Relaxed);
    }
    // The native driver owns no Prisma subprocess or process watcher.
    fn reap(&self) {}
    fn cleanup_watcher(&self) {}
    fn rearm_watcher(&self) -> PoolFuture<'_, (), Self::Error> {
        Box::pin(async { Ok(()) })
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
