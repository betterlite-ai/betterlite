#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_model_budgets::global_spend::{
    EventGroup, ProxyBudgetAlert, ProxyBudgetAlertSink as _,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset, Utc};
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use crate::failure_hook::alerts::ProxyAlerts;
use crate::failure_hook::ports::{
    AlertingClient, BudgetAlertKind, CallInfo, Clock, EntityType, FailureService, ServiceLogging,
    SlackAlert, SlackAlerting, UsageCache,
};

use super::BudgetAlerts;

struct QuietUsage;

#[async_trait]
impl UsageCache for QuietUsage {
    async fn set_local(&self, _key: &str, _value: &str, _ttl: Duration) {}
}

struct QuietLogging;

#[async_trait]
impl ServiceLogging for QuietLogging {
    async fn async_service_failure_hook(
        &self,
        _service: FailureService,
        _duration: Duration,
        _error: &str,
        _call_type: &str,
    ) {
    }
}

struct WallClock;

impl Clock for WallClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}

#[derive(Default)]
struct RecordingSlack {
    calls: Mutex<Vec<(BudgetAlertKind, CallInfo)>>,
}

#[async_trait]
impl SlackAlerting for RecordingSlack {
    fn alerting_configured(&self) -> bool {
        true
    }

    async fn failed_tracking_alert(&self, _error_message: &str, _failing_model: &str) {}

    async fn budget_alerts(&self, kind: BudgetAlertKind, user_info: &CallInfo) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((kind, user_info.clone()));
    }

    async fn send_alert(&self, _alert: SlackAlert<'_>) {}

    async fn response_taking_too_long(&self, _data: Option<JsonMap>) {}
}

fn proxy_alerts(slack: Arc<RecordingSlack>) -> ProxyAlerts {
    ProxyAlerts {
        alerting: Some(vec![AlertingClient::Slack]),
        alert_types: Vec::new(),
        alerting_threshold: Duration::ZERO,
        proxy_base_url: None,
        usage_cache: Arc::new(QuietUsage),
        slack,
        email: None,
        service_logging: Arc::new(QuietLogging),
        sentry: None,
        redactor: None,
        clock: Arc::new(WallClock),
        tasks: TaskTracker::new(),
    }
}

// budget_alerts(type="proxy_budget", user_info=CallInfo(...)), spawned rather than awaited
#[tokio::test]
async fn schedule_spawns_the_proxy_budget_alert() {
    let slack = Arc::new(RecordingSlack::default());
    let alerts = Arc::new(Mutex::new(Some(Arc::new(proxy_alerts(Arc::clone(&slack))))));
    let tasks = TaskTracker::new();
    let sink = BudgetAlerts {
        alerts,
        tasks: tasks.clone(),
    };
    sink.schedule(ProxyBudgetAlert {
        admin_name: "default_user_id".to_owned(),
        token: "sk-token".to_owned(),
        max_budget: Decimal::new(10, 0),
        spend: Decimal::new(75, 1),
        event_group: EventGroup::Proxy,
    });
    tasks.close();
    tasks.wait().await;
    let calls = slack
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(calls.len(), 1_usize);
    let (kind, info) = &calls[0];
    assert_eq!(*kind, BudgetAlertKind::ProxyBudget);
    assert_eq!(info.spend, Decimal::new(75, 1));
    assert_eq!(info.max_budget, Some(Decimal::new(10, 0)));
    assert_eq!(info.token.as_deref(), Some("sk-token"));
    assert_eq!(info.user_id.as_deref(), Some("default_user_id"));
    assert_eq!(info.event_group, EntityType::Proxy);
    assert!(info.soft_budget.is_none());
    assert!(info.customer_id.is_none());
    assert!(info.team_id.is_none());
}
