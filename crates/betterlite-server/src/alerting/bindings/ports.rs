use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::alert_batching::alert_delivery::WebhookAlertError;
use betterlite_logging::alert_dispatch::Alert;
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_logging::latency_alerts::wrapper::response_taking_too_long;
use betterlite_logging::logging_service_events::types::{
    ServiceEvent, ServiceLoggerPayload, ServiceType,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_management::model_alerts::ModelAlertSender;
use chrono::{DateTime, FixedOffset, Local};
use indexmap::IndexMap;

use super::alert_types::{config_alert_type, dispatch_level};
use crate::alerting::budget_alerts::{BudgetAlertCache, BudgetAlertSender, BudgetAlerts};
use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::error::AlertRuntimeError;
use crate::alerting::spend_reports::SpendAlertCache;
use crate::app::callbacks::alerting::spend::{SpendCache, SpendSender};
use crate::failure_hook::ports::{
    BudgetAlertKind, CallInfo, Clock, FailureService, ServiceLogging, SlackAlert, SlackAlerting,
    UsageCache,
};
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

const LANGFUSE_TRACE_KEY: &str = "\u{1faa2} Langfuse Trace";

#[derive(Debug, thiserror::Error)]
pub enum BudgetSendError {
    #[error(transparent)]
    Runtime(#[from] AlertRuntimeError<TransportError>),
    #[error("the customer spend webhook needs WEBHOOK_URL, which is not set")]
    CustomerSpendWebhook,
    #[error("the customer spend webhook was not delivered")]
    Webhook(#[source] WebhookAlertError<TransportError>),
}

// failure_handler times its alert with datetime.now(), the server's local clock
pub(super) struct LocalClock;

impl Clock for LocalClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Local::now().fixed_offset()
    }
}

// ProxyLogging.internal_usage_cache, written local only as update_request_status does
pub(super) struct LocalUsage {
    pub(super) cache: Arc<DualCache<LocalMemoryOps>>,
}

#[async_trait]
impl UsageCache for LocalUsage {
    async fn set_local(&self, key: &str, value: &str, ttl: Duration) {
        let options = CacheOptions {
            ttl: Some(ttl.as_secs_f64()),
            local_only: true,
            refresh_ttl: false,
        };
        let text = Json::Text(value.to_owned());
        self.cache.async_set_cache(key, &text, options).await;
    }
}

#[async_trait]
impl BudgetAlertCache for SpendCache {
    async fn get(&self, key: &str) -> Option<String> {
        SpendAlertCache::get(self, key).await
    }

    async fn set(&self, key: &str, value: &str, ttl_seconds: u32) {
        SpendAlertCache::set(self, key, value, u64::from(ttl_seconds)).await;
    }
}

#[async_trait]
impl BudgetAlertSender for SpendSender {
    type Error = BudgetSendError;

    async fn send_alert(&self, alert: Alert<'_>) -> Result<(), Self::Error> {
        self.runtime
            .send_alert(alert)
            .await
            .map_err(BudgetSendError::from)
    }

    // customer_spend_alert's send_webhook_alert raises without WEBHOOK_URL and only prints a non-200 answer
    async fn send_webhook_alert(&self, event: &WebhookEvent) -> Result<(), Self::Error> {
        match self.runtime.send_webhook_event(event).await {
            Ok(true) => Ok(()),
            Ok(false) => {
                tracing::debug!("the customer spend webhook answered without sending");
                Ok(())
            }
            Err(WebhookAlertError::MissingUrl) => Err(BudgetSendError::CustomerSpendWebhook),
            Err(
                error @ (WebhookAlertError::Url(_)
                | WebhookAlertError::Encode(_)
                | WebhookAlertError::Transport(_)
                | WebhookAlertError::Status { .. }),
            ) => Err(BudgetSendError::Webhook(error)),
        }
    }
}

// SlackAlerting.send_alert on the server's runtime, the sender B4030's management alerts post through
pub struct RuntimeAlertSender {
    pub runtime: Arc<AlertRuntime>,
}

#[async_trait]
impl ModelAlertSender for RuntimeAlertSender {
    type Error = AlertRuntimeError<TransportError>;

    async fn send_alert(&self, alert: Alert<'_>) -> Result<(), Self::Error> {
        self.runtime.send_alert(alert).await
    }
}

fn decision_map(map: JsonMap) -> IndexMap<String, Json> {
    serde_json::from_value(JsonValue::Object(map)).unwrap_or_else(|error| {
        tracing::debug!(%error, "the alert metadata could not be read, so the alert carries none");
        IndexMap::new()
    })
}

// slack_alerting_instance: every call reads the runtime's current alerting, alert types and args
pub(super) struct RuntimeSlack {
    pub(super) runtime: Arc<AlertRuntime>,
}

impl RuntimeSlack {
    fn live_budget_alerts(&self) -> BudgetAlerts<SpendCache, SpendSender> {
        let snapshot = self.runtime.snapshot();
        BudgetAlerts {
            alerting: snapshot.settings.alerting,
            alert_types: snapshot.settings.alert_types,
            alerting_args: snapshot.settings.alerting_args,
            cache: SpendCache {
                cache: snapshot.cache,
            },
            sender: SpendSender {
                runtime: Arc::clone(&self.runtime),
            },
        }
    }
}

#[async_trait]
impl SlackAlerting for RuntimeSlack {
    fn alerting_configured(&self) -> bool {
        self.runtime.snapshot().settings.alerting.is_some()
    }

    async fn failed_tracking_alert(&self, error_message: &str, failing_model: &str) {
        let alerts = self.live_budget_alerts();
        if let Err(error) = alerts
            .failed_tracking_alert(error_message, failing_model)
            .await
        {
            tracing::error!("[Non-Blocking Error] the failed tracking alert was not sent: {error}");
        }
    }

    async fn budget_alerts(&self, kind: BudgetAlertKind, user_info: &CallInfo) {
        let alerts = self.live_budget_alerts();
        if let Err(error) = alerts.budget_alerts(kind, user_info).await {
            tracing::error!("[Non-Blocking Error] the budget alert was not sent: {error}");
        }
    }

    // alerting_handler always passes user_info=None, so the alert carries no webhook event
    async fn send_alert(&self, alert: SlackAlert<'_>) {
        let metadata = decision_map(alert.alerting_metadata.clone());
        let mut kwargs = IndexMap::new();
        if let Some(url) = alert.langfuse_trace {
            kwargs.insert(LANGFUSE_TRACE_KEY.to_owned(), Json::Text(url.to_owned()));
        }
        let sent = self
            .runtime
            .send_alert(Alert {
                message: alert.message,
                level: dispatch_level(alert.level),
                alert_type: config_alert_type(alert.alert_type),
                alerting_metadata: &metadata,
                user_info: None,
                request_model: None,
                api_base: None,
                kwargs: &kwargs,
            })
            .await;
        if let Err(error) = sent {
            tracing::error!("[Non-Blocking Error] the alert was not sent: {error}");
        }
    }

    async fn response_taking_too_long(&self, data: Option<JsonMap>) {
        let request = data.map(decision_map);
        let check = self.runtime.snapshot().hanging_check;
        if let Err(error) = response_taking_too_long(&check, request.as_ref()).await {
            tracing::error!("[Non-Blocking Error] the hanging request check failed: {error}");
        }
    }
}

// ServiceLogging.async_service_failure_hook on the server's one pipeline; the lifespan's first fill has none yet
pub(super) struct ServiceFailures {
    pub(super) state: Option<Weak<ServerState>>,
    pub(super) clock: Arc<dyn Clock>,
}

#[async_trait]
impl ServiceLogging for ServiceFailures {
    async fn async_service_failure_hook(
        &self,
        service: FailureService,
        duration: Duration,
        error: &str,
        call_type: &str,
    ) {
        let Some(state) = self.state.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let wiring = match Slot::wiring(&state) {
            Ok(wiring) => wiring,
            Err(failure) => {
                tracing::error!("the db failure reached no service callback: {failure}");
                return;
            }
        };
        let now = self.clock.now();
        wiring
            .pipeline
            .record(db_failure_event(service, duration, error, call_type, now));
    }
}

fn db_failure_event(
    service: FailureService,
    duration: Duration,
    error: &str,
    call_type: &str,
    now: DateTime<FixedOffset>,
) -> ServiceEvent {
    let service_type = match service {
        FailureService::Db => ServiceType::Postgres,
    };
    ServiceEvent {
        call_id: String::new(),
        payload: ServiceLoggerPayload {
            is_error: true,
            error: Some(error.to_owned()),
            service: service_type,
            duration: duration.as_secs_f64(),
            call_type: call_type.to_owned(),
            caller: None,
            event_metadata: None,
        },
        start_time: now,
        end_time: now,
    }
}
