use std::sync::{Arc, PoisonError};

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::callback_logger::CallbackLogger;

use crate::proxy_logging::state::ProxyLogging;

#[derive(Clone, Default)]
pub(crate) struct AlertLoggers {
    pub metrics: Option<Arc<dyn CallbackLogger>>,
    pub latency: Option<Arc<dyn CallbackLogger>>,
}

impl ProxyLogging {
    pub fn install_alert_loggers(
        &self,
        metrics: Arc<dyn CallbackLogger>,
        latency: Arc<dyn CallbackLogger>,
    ) {
        let handles = AlertLoggers {
            metrics: Some(metrics),
            latency: Some(latency),
        };
        *self
            .alert_logger_handles
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(handles);
        self.register_alert_loggers();
    }

    // LiteLLM adds these to the callback lists and never removes them, so a reload keeps the first handle
    pub(crate) fn register_alert_loggers(&self) {
        let handles = self
            .alert_logger_handles
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(handles) = handles else {
            return;
        };
        let settings = self.core.slack_alerting.snapshot().settings;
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
        let mut registered = self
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
}
