use std::sync::{Arc, PoisonError, Weak};
use std::time::Duration;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use tokio_util::task::TaskTracker;

use super::AlertBindingError;
use super::alert_types::{alerting_clients, hook_alert_types};
use super::ports::{LocalClock, LocalUsage, RuntimeSlack, ServiceFailures};
use crate::failure_hook::alerts::ProxyAlerts;
use crate::failure_hook::ports::Clock;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::state::alerts::FailureAlertsRefill;
use crate::state::ServerState;
use crate::state::auth_key_lookup::failure_hook::DbFailureAlerts;

pub struct FailureAlertInputs<'inputs> {
    pub logging: &'inputs ProxyLogging,
    pub environment: &'inputs (dyn EnvironmentLookup + Send + Sync),
    pub tasks: &'inputs TaskTracker,
    // the server whose logging pipeline receives the db failure; the lifespan's first fill runs before it exists
    pub service_logging: Option<Weak<ServerState>>,
}

// the one ProxyAlerts builder; it replaces the slot every caller reads, also when no alerting is configured
pub fn fill_failure_alerts(
    target: &DbFailureAlerts,
    inputs: FailureAlertInputs<'_>,
) -> Result<(), AlertBindingError> {
    let runtime = inputs.logging.slack_alerting();
    let settings = runtime.snapshot().settings;
    // ProxyAlerts holds a Duration, so a negative threshold counts as zero and one past Duration's range as the longest
    let seconds = settings.alerting_threshold_seconds.max(0.0_f64);
    let alerting_threshold = Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX);
    let clock: Arc<dyn Clock> = Arc::new(LocalClock);
    let service_logging = ServiceFailures {
        state: inputs.service_logging,
        clock: Arc::clone(&clock),
    };
    let alerts = ProxyAlerts {
        alerting: settings.alerting.as_deref().map(alerting_clients),
        alert_types: hook_alert_types(&settings.alert_types)?,
        alerting_threshold,
        proxy_base_url: inputs
            .environment
            .lookup("PROXY_BASE_URL")
            .filter(|url| !url.is_empty()),
        usage_cache: Arc::new(LocalUsage {
            cache: inputs.logging.internal_usage_cache(),
        }),
        slack: Arc::new(RuntimeSlack { runtime }),
        // email_logging_instance is the enterprise email logger, None in open source; legacy email goes through the runtime
        email: None,
        service_logging: Arc::new(service_logging),
        sentry: None,
        redactor: Some(Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?)),
        clock,
        tasks: inputs.tasks.clone(),
    };
    *target.alerts.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(alerts));
    Ok(())
}

pub(super) fn fill_from_server(state: &Arc<ServerState>) -> Result<(), AlertBindingError> {
    let target = state.shared.failure_alerts.as_ref();
    // the lifespan filled the slot over its tracker, which shutdown waits for; a state built without it has none
    let tasks = target
        .alerts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map_or_else(TaskTracker::new, |alerts| alerts.tasks.clone());
    fill_failure_alerts(
        target,
        FailureAlertInputs {
            logging: &state.shared.proxy_logging,
            environment: &state.shared.environment,
            tasks: &tasks,
            service_logging: Some(Arc::downgrade(state)),
        },
    )
}

// the refill handle in ProxyLogging; the state is weak since ProxyLogging lives inside it
pub(super) struct FailureRefill {
    pub(super) state: Weak<ServerState>,
}

impl FailureAlertsRefill for FailureRefill {
    fn refill(&self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if let Err(error) = fill_from_server(&state) {
            tracing::error!("the db failure alerts keep their earlier settings: {error}");
        }
    }
}
