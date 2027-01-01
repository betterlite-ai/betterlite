use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use indexmap::IndexMap;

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
    pub registry: Option<Arc<RwLock<CallbackRegistry>>>,
}

pub fn install_alert_loggers(
    logging: &ProxyLogging,
    metrics: Arc<dyn CallbackLogger>,
    latency: Arc<dyn CallbackLogger>,
) {
    if store_alert_loggers(logging, metrics, latency, None) {
        register_alert_loggers(logging);
    }
}

// fill_registry stores the first pair with the live registry, so the pair callbacks::start builds later adds nothing
pub fn store_alert_loggers(
    logging: &ProxyLogging,
    metrics: Arc<dyn CallbackLogger>,
    latency: Arc<dyn CallbackLogger>,
    registry: Option<Arc<RwLock<CallbackRegistry>>>,
) -> bool {
    let mut stored = logging
        .alert_logger_handles
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let kept = stored.take().unwrap_or_default();
    let first = kept.metrics.is_none();
    *stored = Some(AlertLoggers {
        metrics: kept.metrics.or(Some(metrics)),
        latency: kept.latency.or(Some(latency)),
        refill: kept.refill,
        registry: kept.registry.or(registry),
    });
    drop(stored);
    first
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

// a reload after startup admits the loggers update_values adds, into the registry fill_registry stored
pub fn register_alert_loggers(logging: &ProxyLogging) {
    let admitted = admit_alert_loggers(logging);
    let live = logging
        .alert_logger_handles
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|handles| handles.registry.clone());
    if let Some(registry) = live {
        let mut guard = registry.write().unwrap_or_else(PoisonError::into_inner);
        register_alert_callbacks(&mut guard, admitted);
    }
}

// LiteLLM adds these to the callback lists and never removes them, so a reload keeps the first handle
pub fn admit_alert_loggers(logging: &ProxyLogging) -> Vec<(Arc<dyn CallbackLogger>, CallbackList)> {
    let stored = logging
        .alert_logger_handles
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let Some(handles) = stored else {
        return Vec::new();
    };
    let Some(digest) = admission(logging) else {
        return Vec::new();
    };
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
    let admitted = [
        (registered.metrics.clone(), CallbackList::Callbacks),
        (registered.latency.clone(), CallbackList::Success),
    ];
    drop(registered);
    admitted
        .into_iter()
        .filter_map(|(logger, list)| logger.map(|admitted_logger| (admitted_logger, list)))
        .collect()
}

// None while neither Slack nor Teams alerting is on, else whether a digest type also brings SlackAlerting into litellm.callbacks
fn admission(logging: &ProxyLogging) -> Option<bool> {
    let settings = logging.core.slack_alerting.snapshot().settings;
    let reaches_slack = settings.alerting.as_ref().is_some_and(|destinations| {
        destinations.iter().any(|destination| {
            matches!(
                destination,
                AlertDestination::Slack | AlertDestination::MsTeams
            )
        })
    });
    let digest = settings.alert_types.iter().any(|alert_type| {
        matches!(
            alert_type,
            AlertType::DailyReports | AlertType::OutageAlerts | AlertType::RegionOutageAlerts
        )
    });
    reaches_slack.then_some(digest)
}

// update_values adds SlackAlerting to litellm.callbacks and the latency method to success_callback; a repeat finds it already there
pub fn register_alert_callbacks(
    registry: &mut CallbackRegistry,
    admitted: Vec<(Arc<dyn CallbackLogger>, CallbackList)>,
) {
    for (logger, list) in admitted {
        let identity = CallbackIdentity {
            class_name: logger.callback_name().to_owned(),
            attributes: IndexMap::new(),
        };
        let registration = registry.register(identity, CallbackSink::Logger(logger), list);
        tracing::debug!(?registration, "alert callback registration");
    }
}
