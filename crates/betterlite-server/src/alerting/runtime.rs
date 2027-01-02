pub mod email;
pub mod error;
pub mod options;
pub mod settings;
pub mod update;

mod assemble;
mod clock;
mod delivery;
mod environment;
mod hanging;
mod tests;
mod webhook;

use std::sync::{Arc, PoisonError};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::alert_batching::alert_delivery::{AlertDelivery, WebhookAlertError};
use betterlite_logging::alert_dispatch::Alert;
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_logging::hanging_requests::check::AlertingHangingRequestCheck;
use betterlite_logging::http_analytics_loggers::delivery::{Delivery, PooledDelivery};

use self::assemble::{RuntimeInner, assemble};
use self::email::LegacyEmailPort;
use self::error::AlertRuntimeError;
use self::options::RuntimeOptions;
use self::settings::RuntimeSettings;
use self::update::{RuntimeUpdate, apply_update};
use self::webhook::BudgetWebhookAlert;

// SlackAlerting as one long-lived value: construction never starts a loop, and updates keep the handles
pub struct AlertRuntime<D = PooledDelivery> {
    inner: Arc<RuntimeInner<D>>,
}

pub struct RuntimeSnapshot<D = PooledDelivery> {
    pub settings: RuntimeSettings,
    pub delivery: Arc<AlertDelivery<D>>,
    pub cache: Arc<DualCache<LocalMemoryOps>>,
    pub hanging_check: Arc<AlertingHangingRequestCheck>,
}

impl AlertRuntime<PooledDelivery> {
    pub fn new(options: RuntimeOptions) -> Result<Self, AlertRuntimeError<TransportError>> {
        let delivery = PooledDelivery {
            client: options.client.clone(),
        };
        Self::with_delivery(delivery, options)
    }
}

impl<D> AlertRuntime<D>
where
    D: Delivery + 'static,
{
    // SlackAlerting.send_webhook_alert: the event's model_dump_json posted to the runtime's WEBHOOK_URL
    pub async fn send_webhook_event(
        &self,
        event: &WebhookEvent,
    ) -> Result<bool, WebhookAlertError<D::Error>> {
        let delivery = &self.inner.delivery;
        delivery
            .send_webhook_alert(&BudgetWebhookAlert::from_event(event))
            .await
    }

    pub(crate) fn with_delivery(
        delivery: D,
        options: RuntimeOptions,
    ) -> Result<Self, AlertRuntimeError<D::Error>> {
        Ok(Self {
            inner: assemble(delivery, options)?,
        })
    }

    #[must_use]
    pub fn snapshot(&self) -> RuntimeSnapshot<D> {
        let settings = {
            let guard = self
                .inner
                .settings
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        RuntimeSnapshot {
            settings,
            delivery: Arc::clone(&self.inner.delivery),
            cache: Arc::clone(&self.inner.cache),
            hanging_check: Arc::clone(&self.inner.hanging_check),
        }
    }

    // SlackAlerting.update_values, with the flush requests served by B4021's owner
    pub fn update_values(&self, update: RuntimeUpdate) -> Result<(), AlertRuntimeError<D::Error>> {
        let inner = &self.inner;
        let outcome = {
            let mut settings = inner
                .settings
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            apply_update(
                &mut settings,
                update,
                inner.environment.as_ref(),
                inner.environment_frequency,
            )
        };
        let (digest_config, log_to_console) = {
            let settings = inner
                .settings
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            (
                settings.alert_type_config.clone(),
                settings.alerting_args.log_to_console,
            )
        };
        inner.delivery.digests.set_config(digest_config);
        inner.delivery.set_log_to_console(log_to_console);
        // destinations and args both ask B4021's owner, which cannot finish between the two requests
        if !outcome.flushes.is_empty() {
            inner.delivery.ensure_started(&inner.tasks);
        }
        outcome
            .failure
            .map_or_else(|| Ok(()), |failure| Err(AlertRuntimeError::Config(failure)))
    }

    pub async fn send_alert(&self, alert: Alert<'_>) -> Result<(), AlertRuntimeError<D::Error>> {
        self.inner.dispatch(alert).await?;
        Ok(())
    }

    pub async fn send_key_invitation_email(
        &self,
        event: &WebhookEvent,
    ) -> Result<bool, AlertRuntimeError<D::Error>> {
        let Some(port) = self.inner.attached_email_port() else {
            return Err(AlertRuntimeError::UnboundEmailPort);
        };
        Ok(port.send_key_invitation_email(event).await)
    }

    // B8891 supplies the one value behind both B4022's budget email and B4023's invitations
    pub fn attach_email_port(
        &self,
        port: Arc<dyn LegacyEmailPort>,
    ) -> Result<(), AlertRuntimeError<D::Error>> {
        let mut slot = self
            .inner
            .email_port
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return Err(AlertRuntimeError::EmailPortAlreadyAttached);
        }
        *slot = Some(port);
        drop(slot);
        Ok(())
    }
}
