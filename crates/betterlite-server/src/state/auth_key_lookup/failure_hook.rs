use std::sync::{Arc, Mutex, PoisonError};

use betterlite_db::combined_key_read::ports::{FailureHook, HookFuture, KeyFailureHook};

use crate::failure_hook::alerts::ProxyAlerts;
use crate::guardrails::callback_caps::errors::ProxyHookError;

// The key read's failure hook, forwarded to the proxy's alerting handler as LiteLLM's ProxyLogging does.
pub(crate) struct AlertsKeyFailureHook {
    pub(crate) alerts: Arc<Mutex<Option<Arc<ProxyAlerts>>>>,
}

impl KeyFailureHook for AlertsKeyFailureHook {
    fn schedule(&self, hook: FailureHook) -> HookFuture {
        let pending = self
            .alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(alerts) = pending else {
            return Box::pin(async {});
        };
        let error = ProxyHookError::Other(hook.failure.to_string());
        let duration = hook.duration;
        let call_type = hook.call_type;
        let traceback = hook.traceback;
        Box::pin(async move {
            alerts
                .failure_handler(&error, duration, call_type, &traceback)
                .await;
        })
    }
}
