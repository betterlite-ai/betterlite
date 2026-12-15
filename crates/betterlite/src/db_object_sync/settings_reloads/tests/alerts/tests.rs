#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::failure_hook::alerts::ProxyAlerts;
use betterlite_server_guardrails::failure_hook::ports::{
    AlertType, AlertingClient, BudgetAlertKind, CallInfo, Clock, FailureService, ServiceLogging,
    SlackAlert, SlackAlerting, UsageCache,
};
use chrono::{DateTime, FixedOffset};
use tokio_util::task::TaskTracker;

use super::support::{Harness, dual_cache, moment};

#[derive(Default)]
pub(super) struct RecordedAlerts {
    messages: Mutex<Vec<String>>,
    operations: Mutex<Vec<String>>,
}

impl Clock for RecordedAlerts {
    fn now(&self) -> DateTime<FixedOffset> {
        moment(1).fixed_offset()
    }
}

#[async_trait]
impl UsageCache for RecordedAlerts {
    async fn set_local(&self, _key: &str, _value: &str, _ttl: Duration) {}
}

#[async_trait]
impl ServiceLogging for RecordedAlerts {
    async fn async_service_failure_hook(
        &self,
        _service: FailureService,
        _duration: Duration,
        _error: &str,
        call_type: &str,
    ) {
        self.operations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call_type.to_owned());
    }
}

#[async_trait]
impl SlackAlerting for RecordedAlerts {
    fn alerting_configured(&self) -> bool {
        true
    }

    async fn failed_tracking_alert(&self, _error_message: &str, _failing_model: &str) {}

    async fn budget_alerts(&self, _kind: BudgetAlertKind, _info: &CallInfo) {}

    async fn send_alert(&self, alert: SlackAlert<'_>) {
        self.messages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(alert.message.to_owned());
    }

    async fn response_taking_too_long(&self, _data: Option<JsonMap>) {}
}

pub(super) fn proxy_alerts(recorded: &Arc<RecordedAlerts>) -> Arc<ProxyAlerts> {
    Arc::new(ProxyAlerts {
        alerting: Some(vec![AlertingClient::Slack]),
        alert_types: vec![AlertType::DbExceptions],
        alerting_threshold: Duration::ZERO,
        proxy_base_url: None,
        usage_cache: Arc::<RecordedAlerts>::clone(recorded),
        slack: Arc::<RecordedAlerts>::clone(recorded),
        email: None,
        service_logging: Arc::<RecordedAlerts>::clone(recorded),
        sentry: None,
        redactor: None,
        clock: Arc::<RecordedAlerts>::clone(recorded),
        tasks: TaskTracker::new(),
    })
}

#[tokio::test]
async fn failed_beta_header_read_alerts_the_proxy() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let mut reloads = harness.reloads(&dual);
    let recorded = Arc::new(RecordedAlerts::default());
    let alerts = proxy_alerts(&recorded);
    reloads.ports.alerts = Arc::clone(&alerts);
    reloads.reload_beta_headers().await;
    alerts.tasks.close();
    alerts.tasks.wait().await;
    let operations = recorded
        .operations
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(operations.as_slice(), ["get_generic_data"]);
    drop(operations);
    let messages = recorded
        .messages
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].contains("DB read/write call failed"));
    assert!(messages[0].contains("get_generic_data"));
}
