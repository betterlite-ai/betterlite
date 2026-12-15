use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_db::combined_key_read::ports::{FailureHook, HookFuture, KeyFailureHook};
use betterlite_db::db_lifecycle::health::HealthFailure;
use betterlite_db::db_lifecycle::{HealthFailureReporter, LifecycleFuture};

use crate::failure_hook::alerts::ProxyAlerts;
use crate::guardrails::callback_caps::errors::ProxyHookError;

// The failure handle the key read and the database health check share, forwarded to the proxy's alerting handler as LiteLLM's ProxyLogging does.
#[derive(Default)]
pub struct DbFailureAlerts {
    pub(crate) alerts: Arc<Mutex<Option<Arc<ProxyAlerts>>>>,
}

impl KeyFailureHook for DbFailureAlerts {
    fn schedule(&self, hook: FailureHook) -> HookFuture {
        self.schedule_failure(
            ProxyHookError::Other(hook.failure.to_string()),
            hook.duration,
            hook.call_type,
            hook.traceback,
        )
    }
}

impl HealthFailureReporter for DbFailureAlerts {
    fn report(&self, failure: HealthFailure) -> LifecycleFuture<'_, ()> {
        self.schedule_failure(
            ProxyHookError::Other(failure.message),
            failure.duration,
            "health_check",
            failure.traceback,
        )
    }
}

impl DbFailureAlerts {
    fn schedule_failure(
        &self,
        error: ProxyHookError,
        duration: Duration,
        call_type: &'static str,
        traceback: String,
    ) -> HookFuture {
        let pending = self
            .alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(alerts) = pending else {
            return Box::pin(async {});
        };
        Box::pin(async move {
            alerts
                .failure_handler(&error, duration, call_type, &traceback)
                .await;
        })
    }
}

mod tests;
