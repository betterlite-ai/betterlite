use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use super::ServingReconnect;
use crate::auth_reconnect::engine::ReconnectEngine as _;
use crate::auth_reconnect::request::ReconnectRequest;
use crate::auth_reconnect::stale::StaleReadEngine;
use crate::combined_key_read::ports::{PlanReconnect, ReconnectFuture};
use crate::database_faults::reconnect::DbReconnect;
use crate::database_faults::{DbError, ErrorType};
use crate::database_refresh::generation::Observation;
use crate::database_refresh::native::NativePool;
use crate::db_lifecycle::LifecycleFuture;
use crate::db_lifecycle::read_only::ReconnectControl;

fn retry_timeout(seconds: f64) -> Result<Duration, DbError> {
    Duration::try_from_secs_f64(seconds).map_err(|source| DbError {
        error_type: ErrorType::Other,
        message: format!("the reconnect timeout {seconds} is not a duration: {source}"),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    })
}

// call_with_db_reconnect_retry reads the client's _db_auth_reconnect_* values and passes them back on each attempt
impl DbReconnect for Arc<ServingReconnect> {
    fn reconnect_timeout_seconds(&self) -> Option<f64> {
        Some(self.settings.auth_timeout.as_secs_f64())
    }

    fn reconnect_lock_timeout_seconds(&self) -> Option<f64> {
        Some(self.settings.auth_lock_timeout.as_secs_f64())
    }

    fn attempt_db_reconnect<'client>(
        &'client mut self,
        reason: &'client str,
        timeout_seconds: f64,
        lock_timeout_seconds: f64,
    ) -> Pin<Box<dyn Future<Output = Result<bool, DbError>> + Send + 'client>> {
        Box::pin(async move {
            let request = ReconnectRequest {
                reason,
                force: false,
                force_recreate: false,
                timeout: Some(retry_timeout(timeout_seconds)?),
                lock_timeout: Some(retry_timeout(lock_timeout_seconds)?),
                database_url: None,
            };
            Ok(ServingReconnect::attempt_with_url(self, &request, None).await)
        })
    }
}

impl PlanReconnect for ServingReconnect {
    type Handle = NativePool;

    fn read_target(&self) -> Observation<NativePool> {
        self.policy.engine().read_target()
    }

    fn attempt<'reconnect>(
        &'reconnect self,
        request: &'reconnect ReconnectRequest<'_>,
        stale: Option<&'reconnect StaleReadEngine<NativePool>>,
    ) -> ReconnectFuture<'reconnect> {
        Box::pin(async move { Ok(Self::attempt_with_url(self, request, stale).await) })
    }
}

// _db_health_watchdog_loop and recreate_read_only_writer pass neither force nor a lock timeout
async fn watchdog_attempt(
    reconnect: &ServingReconnect,
    reason: &str,
    timeout: Option<Duration>,
    force_recreate: bool,
) -> bool {
    let request = ReconnectRequest {
        reason,
        force: false,
        force_recreate,
        timeout,
        lock_timeout: None,
        database_url: None,
    };
    reconnect.attempt_with_url(&request, None).await
}

impl ReconnectControl for ServingReconnect {
    fn reconnect<'borrow>(
        &'borrow self,
        reason: &'borrow str,
        timeout: Option<Duration>,
    ) -> LifecycleFuture<'borrow, bool> {
        Box::pin(watchdog_attempt(self, reason, timeout, false))
    }

    fn force_recreate<'borrow>(
        &'borrow self,
        reason: &'borrow str,
        timeout: Option<Duration>,
    ) -> LifecycleFuture<'borrow, bool> {
        Box::pin(watchdog_attempt(self, reason, timeout, true))
    }
}
