use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use betterlite_db::auth_reconnect::engine::{EngineState, ReconnectEngine};
use betterlite_db::auth_reconnect::policy::AuthReconnect;
use betterlite_db::auth_reconnect::request::ReconnectRequest;
use betterlite_db::database_refresh::generation::Observation;
use betterlite_db::database_refresh::handle::PoolFuture;
use betterlite_db::db_lifecycle::health::HealthTarget as _;
use betterlite_db::db_lifecycle::read_only::ReconnectControl;
use betterlite_db::db_lifecycle::{LifecycleDatabase as _, LifecycleFuture, ProxyStateSink};
use betterlite_db::postgres_store::session::PostgresStore;
use secrecy::SecretString;

use super::LifecycleDatabaseError;
use super::postgres::{PostgresLifecycle, reader_available, report_reader_failure};
use crate::proxy_state::{ProxyState, ProxyStateVariable};

pub(super) struct PostgresReconnect {
    pub(super) policy: AuthReconnect<PostgresLifecycle>,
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
            generation: self.generation(),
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
            if !self.recover_writer(expected_generation).await? {
                return Ok(false);
            }
            self.mark_writer_recovered();
            if let Some(reader) = &self.reader {
                let failed = reader_available(reader, self.reader_generation.as_deref())
                    .await
                    .err();
                if let Some(error) = &failed {
                    report_reader_failure(error);
                }
                self.availability
                    .reader_unavailable
                    .store(failed.is_some(), Ordering::SeqCst);
            }
            Ok(true)
        })
    }

    fn writer_read_only(&self) -> PoolFuture<'_, bool, Self::Error> {
        self.writer_is_read_only()
    }

    fn writer_select_one(&self) -> PoolFuture<'_, (), Self::Error> {
        self.probe()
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
