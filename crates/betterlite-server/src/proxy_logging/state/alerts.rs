use std::sync::{Arc, PoisonError};

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::callback_logger::CallbackLogger;

use crate::proxy_logging::state::ProxyLogging;

// the db failure alerts keep the settings they were built with, so update_values asks install's handle to build them again
pub trait FailureAlertsRefill: Send + Sync {
    fn refill(&self);
}

#[derive(Clone, Default)]
pub(crate) struct AlertLoggers {
    pub metrics: Option<Arc<dyn CallbackLogger>>,
    pub latency: Option<Arc<dyn CallbackLogger>>,
    pub refill: Option<Arc<dyn FailureAlertsRefill>>,
}

pub fn install_alert_loggers(
    logging: &ProxyLogging,
    metrics: Arc<dyn CallbackLogger>,
    latency: Arc<dyn CallbackLogger>,
) {
    let mut stored = logging
        .alert_logger_handles
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let refill = stored.as_ref().and_then(|handles| handles.refill.clone());
    *stored = Some(AlertLoggers {
        metrics: Some(metrics),
        latency: Some(latency),
        refill,
    });
    drop(stored);
    register_alert_loggers(logging);
}

// the first handle stays, so a second install over the same ProxyLogging adds nothing
pub fn install_failure_refill(
    logging: &ProxyLogging,
    refill: Arc<dyn FailureAlertsRefill>,
) -> bool {
    let mut stored = logging
        .alert_logger_handles
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let handles = stored.get_or_insert_with(AlertLoggers::default);
    let first = handles.refill.is_none();
    if first {
        handles.refill = Some(refill);
    }
    drop(stored);
    first
}

pub fn refill_failure_alerts(logging: &ProxyLogging) {
    let refill = logging
        .alert_logger_handles
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|handles| handles.refill.clone());
    if let Some(handle) = refill {
        handle.refill();
    }
}

// LiteLLM adds these to the callback lists and never removes them, so a reload keeps the first handle
pub fn register_alert_loggers(logging: &ProxyLogging) {
    let stored = logging
        .alert_logger_handles
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let Some(handles) = stored else {
        return;
    };
    let settings = logging.core.slack_alerting.snapshot().settings;
    let reaches_slack = settings.alerting.as_ref().is_some_and(|destinations| {
        destinations.iter().any(|destination| {
            matches!(
                destination,
                AlertDestination::Slack | AlertDestination::MsTeams
            )
        })
    });
    if !reaches_slack {
        return;
    }
    let digest = settings.alert_types.iter().any(|alert_type| {
        matches!(
            alert_type,
            AlertType::DailyReports | AlertType::OutageAlerts | AlertType::RegionOutageAlerts
        )
    });
    let mut registered = logging
        .alert_loggers
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if registered.metrics.is_none() && digest {
        registered.metrics = handles.metrics;
    }
    if registered.latency.is_none() {
        registered.latency = handles.latency;
    }
}
