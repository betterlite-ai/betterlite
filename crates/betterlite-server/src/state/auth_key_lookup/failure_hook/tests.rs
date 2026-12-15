#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::combined_key_read::error::KeyReadError;
use betterlite_db::combined_key_read::ports::{FailureHook, KeyFailureHook as _};
use betterlite_db::db_lifecycle::HealthFailureReporter as _;
use betterlite_db::db_lifecycle::health::HealthFailure;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset, Utc};
use tokio_util::task::TaskTracker;

use super::DbFailureAlerts;
use crate::failure_hook::alerts::ProxyAlerts;
use crate::failure_hook::ports::{
    AlertType, BudgetAlertKind, CallInfo, Clock, FailureService, ServiceLogging, SlackAlert,
    SlackAlerting, UsageCache,
};

#[derive(Clone)]
struct ServiceCall {
    service: FailureService,
    duration: Duration,
    error: String,
    call_type: String,
}

#[derive(Default)]
struct RecordingService {
    calls: Mutex<Vec<ServiceCall>>,
}

impl RecordingService {
    fn calls(&self) -> Vec<ServiceCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ServiceLogging for RecordingService {
    async fn async_service_failure_hook(
        &self,
        service: FailureService,
        duration: Duration,
        error: &str,
        call_type: &str,
    ) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ServiceCall {
                service,
                duration,
                error: error.to_owned(),
                call_type: call_type.to_owned(),
            });
    }
}

struct QuietUsage;

#[async_trait]
impl UsageCache for QuietUsage {
    async fn set_local(&self, _key: &str, _value: &str, _ttl: Duration) {}
}

struct QuietSlack;

#[async_trait]
impl SlackAlerting for QuietSlack {
    fn alerting_configured(&self) -> bool {
        false
    }

    async fn failed_tracking_alert(&self, _error_message: &str, _failing_model: &str) {}

    async fn budget_alerts(&self, _kind: BudgetAlertKind, _user_info: &CallInfo) {}

    async fn send_alert(&self, _alert: SlackAlert<'_>) {}

    async fn response_taking_too_long(&self, _data: Option<JsonMap>) {}
}

struct QuietClock;

impl Clock for QuietClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}

struct AlertsHarness {
    alerts: Arc<ProxyAlerts>,
    service: Arc<RecordingService>,
    tasks: TaskTracker,
}

fn alerts_with(alert_types: Vec<AlertType>) -> AlertsHarness {
    let service = Arc::new(RecordingService::default());
    let tasks = TaskTracker::new();
    let alerts = Arc::new(ProxyAlerts {
        alerting: None,
        alert_types,
        alerting_threshold: Duration::ZERO,
        proxy_base_url: None,
        usage_cache: Arc::new(QuietUsage),
        slack: Arc::new(QuietSlack),
        email: None,
        service_logging: Arc::clone(&service),
        sentry: None,
        redactor: None,
        clock: Arc::new(QuietClock),
        tasks: tasks.clone(),
    });
    AlertsHarness {
        alerts,
        service,
        tasks,
    }
}

fn key_failure_hook() -> FailureHook {
    FailureHook {
        call_type: "get_data",
        message: "the key read failed".to_owned(),
        traceback: "the key read traceback".to_owned(),
        duration: Duration::from_millis(25),
        failure: KeyReadError::MissingToken,
    }
}

#[tokio::test]
async fn db_failure_alerts_report_health_failure_with_health_check_call_type() {
    let harness = alerts_with(vec![AlertType::DbExceptions]);
    let handle = DbFailureAlerts::default();
    *handle.alerts.lock().unwrap_or_else(PoisonError::into_inner) =
        Some(Arc::clone(&harness.alerts));
    let message = "the connection dropped".to_owned();
    let traceback =
        "LiteLLM Prisma Client Exception health_check(): the connection dropped\nCaused by: the pool timed out"
            .to_owned();
    let expected = format!("{message}{traceback}");
    let duration = Duration::from_secs(3);
    handle
        .report(HealthFailure {
            message,
            duration,
            traceback,
        })
        .await;
    harness.tasks.close();
    harness.tasks.wait().await;
    let calls = harness.service.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].service, FailureService::Db);
    assert_eq!(calls[0].call_type, "health_check");
    assert_eq!(calls[0].duration, duration);
    assert_eq!(calls[0].error, expected);
}

#[tokio::test]
async fn db_failure_alerts_report_with_empty_slot_completes_without_sending() {
    let handle = DbFailureAlerts::default();
    handle
        .report(HealthFailure {
            message: "the connection dropped".to_owned(),
            duration: Duration::from_secs(1),
            traceback: "the health traceback".to_owned(),
        })
        .await;
    handle.schedule(key_failure_hook()).await;
    assert!(
        handle
            .alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    );
}

#[tokio::test]
async fn db_failure_alerts_proxy_without_db_exceptions_records_nothing() {
    let harness = alerts_with(vec![AlertType::LlmExceptions]);
    let handle = DbFailureAlerts::default();
    *handle.alerts.lock().unwrap_or_else(PoisonError::into_inner) =
        Some(Arc::clone(&harness.alerts));
    handle
        .report(HealthFailure {
            message: "the connection dropped".to_owned(),
            duration: Duration::from_secs(2),
            traceback: "LiteLLM Prisma Client Exception health_check(): the connection dropped"
                .to_owned(),
        })
        .await;
    handle.schedule(key_failure_hook()).await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert!(harness.service.calls().is_empty());
}

#[tokio::test]
async fn db_failure_alerts_key_read_and_health_failures_share_the_slot() {
    let harness = alerts_with(vec![AlertType::DbExceptions]);
    let slot = Arc::new(Mutex::new(None::<Arc<ProxyAlerts>>));
    let key_handle = DbFailureAlerts {
        alerts: Arc::clone(&slot),
    };
    let health_handle = DbFailureAlerts {
        alerts: Arc::clone(&slot),
    };
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&harness.alerts));
    let hook = key_failure_hook();
    let key_traceback = hook.traceback.clone();
    let key_message = hook.failure.to_string();
    let expected_key = format!("{key_message}{key_traceback}");
    key_handle.schedule(hook).await;
    let health_message = "the connection dropped".to_owned();
    let health_traceback =
        "LiteLLM Prisma Client Exception health_check(): the connection dropped".to_owned();
    let expected_health = format!("{health_message}{health_traceback}");
    health_handle
        .report(HealthFailure {
            message: health_message,
            duration: Duration::from_secs(4),
            traceback: health_traceback,
        })
        .await;
    harness.tasks.close();
    harness.tasks.wait().await;
    let calls = harness.service.calls();
    assert_eq!(calls.len(), 2);
    let key_call = calls
        .iter()
        .find(|call| call.call_type.as_str() == "get_data")
        .expect("the key read failure reached the alerting");
    assert_eq!(key_call.service, FailureService::Db);
    assert_eq!(key_call.error, expected_key);
    let health_call = calls
        .iter()
        .find(|call| call.call_type.as_str() == "health_check")
        .expect("the health failure reached the alerting");
    assert_eq!(health_call.service, FailureService::Db);
    assert_eq!(health_call.error, expected_health);
}
