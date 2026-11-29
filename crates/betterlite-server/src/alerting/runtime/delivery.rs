use std::sync::{Arc, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::budget::BudgetAlertSink;
use betterlite_logging::alert_dispatch::{Alert, AlertDispatcher, SendAlertError};
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_logging::hanging_requests::status::CompletionStatusCache;
use betterlite_logging::http_analytics_loggers::delivery::Delivery;
use betterlite_logging::latency_alerts::settings::{
    RequestAlertSettings, RequestAlertSettingsSource,
};
use betterlite_logging::latency_alerts::sink::AlertSink;
use betterlite_models::decisions::Json;

use super::assemble::RuntimeInner;
use super::email::LegacyEmailPort;
use super::error::RuntimeSinkError;
use super::webhook::BudgetWebhookAlert;

// litellm sends through the live SlackAlerting object, so the detector and its alerts follow updates
pub(crate) struct RuntimeAlertSink<D> {
    pub(crate) runtime: Weak<RuntimeInner<D>>,
}

#[async_trait]
impl<D> AlertSink for RuntimeAlertSink<D>
where
    D: Delivery + 'static,
{
    async fn send_alert(&self, alert: Alert<'_>) {
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        if let Err(error) = runtime.dispatch(alert).await {
            tracing::error!(error = %error, "the alert could not be sent");
        }
    }
}

// AlertingHangingRequestCheck reads the settings of the object it was built for on every pass
pub(crate) struct LiveAlertSettings<D> {
    pub(crate) runtime: Weak<RuntimeInner<D>>,
    pub(crate) construction: RequestAlertSettings,
}

impl<D> RequestAlertSettingsSource for LiveAlertSettings<D>
where
    D: Delivery + 'static,
{
    fn current(&self) -> RequestAlertSettings {
        let Some(runtime) = self.runtime.upgrade() else {
            return self.construction.clone();
        };
        let settings = runtime
            .settings
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        RequestAlertSettings {
            alerting_configured: settings.alerting.is_some(),
            alert_types: settings.alert_types.clone(),
            alerting_threshold_seconds: settings.alerting_threshold_seconds,
        }
    }
}

pub(crate) struct LiveCompletionStatus {
    pub(crate) cache: Arc<DualCache<LocalMemoryOps>>,
}

#[async_trait]
impl CompletionStatusCache for LiveCompletionStatus {
    async fn local_get(&self, key: &str) -> Option<Json> {
        self.cache.async_get_cache(key, true).await
    }
}

impl<D> RuntimeInner<D>
where
    D: Delivery + 'static,
{
    pub(crate) async fn dispatch(
        &self,
        alert: Alert<'_>,
    ) -> Result<(), SendAlertError<RuntimeSinkError<D::Error>>> {
        let (alerting, alert_types, alert_to_webhook_url, default_webhook_url) = {
            let settings = self.settings.read().unwrap_or_else(PoisonError::into_inner);
            (
                settings.alerting.clone(),
                settings.alert_types.clone(),
                settings.alert_to_webhook_url.clone().unwrap_or_default(),
                settings.default_webhook_url.clone(),
            )
        };
        let dispatcher = AlertDispatcher {
            alerting,
            alert_types,
            alert_to_webhook_url,
            default_webhook_url,
            delivery: &self.delivery,
            sink: self,
            tasks: &self.tasks,
        };
        dispatcher.send_alert(alert).await
    }

    pub(crate) fn attached_email_port(&self) -> Option<Arc<dyn LegacyEmailPort>> {
        self.email_port
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl<D> BudgetAlertSink for RuntimeInner<D>
where
    D: Delivery + 'static,
{
    type Error = RuntimeSinkError<D::Error>;

    async fn send_budget_webhook(&self, event: &WebhookEvent) -> Result<(), Self::Error> {
        let sent = self
            .delivery
            .send_webhook_alert(&BudgetWebhookAlert::from_event(event))
            .await
            .map_err(RuntimeSinkError::Webhook)?;
        if !sent {
            tracing::debug!("the budget webhook answered without sending");
        }
        Ok(())
    }

    async fn send_budget_email(
        &self,
        event: &WebhookEvent,
        alert_type: AlertType,
    ) -> Result<(), Self::Error> {
        let Some(port) = self.attached_email_port() else {
            return Err(RuntimeSinkError::UnboundEmailPort);
        };
        port.send_budget_email(event, alert_type).await?;
        Ok(())
    }
}
