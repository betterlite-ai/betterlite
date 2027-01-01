#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::combined_key_read::error::KeyReadError;
use betterlite_db::combined_key_read::ports::{FailureHook, KeyFailureHook as _};
use betterlite_db::db_lifecycle::HealthFailureReporter as _;
use betterlite_db::db_lifecycle::health::HealthFailure;
use betterlite_db::spend_log_storage::rows::writer::{
    SpendLogFailureEvent, SpendLogFailureSink as _,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset, Utc};
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::DbFailureAlerts;
use crate::failure_hook::alerts::ProxyAlerts;
use crate::failure_hook::ports::{
    AlertType, BudgetAlertKind, CallInfo, Clock, FailureService, ServiceLogging, SlackAlert,
    SlackAlerting, UsageCache,
};
use crate::routes::tests::auth_state;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::config as lookup_config;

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
    let service_logging: Arc<dyn ServiceLogging> = Arc::<RecordingService>::clone(&service);
    let tasks = TaskTracker::new();
    let alerts = Arc::new(ProxyAlerts {
        alerting: None,
        alert_types,
        alerting_threshold: Duration::ZERO,
        proxy_base_url: None,
        usage_cache: Arc::new(QuietUsage),
        slack: Arc::new(QuietSlack),
        email: None,
        service_logging,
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

struct ExpectedCall {
    error: String,
    duration: Duration,
}

struct ExpectedPair {
    key: ExpectedCall,
    health: ExpectedCall,
}

fn assert_db_call(call: &ServiceCall, call_type: &str, expected: &ExpectedCall) {
    assert_eq!(call.service, FailureService::Db);
    assert_eq!(call.call_type.as_str(), call_type);
    assert_eq!(call.error, expected.error);
    assert_eq!(call.duration, expected.duration);
}

fn assert_pair(service: &RecordingService, expected: &ExpectedPair) {
    let calls = service.calls();
    assert_eq!(calls.len(), 2);
    assert_db_call(&calls[0], "get_data", &expected.key);
    assert_db_call(&calls[1], "health_check", &expected.health);
}

async fn exchange_pair(
    key_handle: &DbFailureAlerts,
    health_handle: &DbFailureAlerts,
) -> ExpectedPair {
    let hook = key_failure_hook();
    let key_duration = hook.duration;
    let key_error = format!("{}{}", hook.failure, hook.traceback);
    key_handle.schedule(hook).await;
    let message = "the connection dropped".to_owned();
    let traceback =
        "LiteLLM Prisma Client Exception health_check(): the connection dropped".to_owned();
    let health_error = format!("{message}{traceback}");
    let health_duration = Duration::from_secs(4);
    health_handle
        .report(HealthFailure {
            message,
            duration: health_duration,
            traceback,
        })
        .await;
    ExpectedPair {
        key: ExpectedCall {
            error: key_error,
            duration: key_duration,
        },
        health: ExpectedCall {
            error: health_error,
            duration: health_duration,
        },
    }
}

#[tokio::test]
async fn db_failure_alerts_report_health_failure_with_health_check_call_type() {
    let harness = alerts_with(vec![AlertType::DbExceptions]);
    let handle = DbFailureAlerts::default();
    *handle.alerts.lock().unwrap_or_else(PoisonError::into_inner) = Some(harness.alerts);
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
    *handle.alerts.lock().unwrap_or_else(PoisonError::into_inner) = Some(harness.alerts);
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
    let first = alerts_with(vec![AlertType::DbExceptions]);
    let slot = Arc::new(Mutex::new(None));
    let key_handle = DbFailureAlerts {
        alerts: Arc::clone(&slot),
    };
    let health_handle = DbFailureAlerts {
        alerts: Arc::clone(&slot),
    };
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(first.alerts);
    let first_expected = exchange_pair(&key_handle, &health_handle).await;
    first.tasks.close();
    first.tasks.wait().await;
    assert_pair(&first.service, &first_expected);
    let second = alerts_with(vec![AlertType::DbExceptions]);
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(second.alerts);
    let second_expected = exchange_pair(&key_handle, &health_handle).await;
    second.tasks.close();
    second.tasks.wait().await;
    assert_pair(&second.service, &second_expected);
    assert_eq!(first.service.calls().len(), 2);
}

#[tokio::test]
async fn db_failure_alerts_composed_key_reader_reports_get_data_failure() {
    let harness = alerts_with(vec![AlertType::DbExceptions]);
    let settings = lookup_config(Some(&SecretString::from(
        "postgresql://betterlite:betterlite@127.0.0.1:1/betterlite",
    )));
    let state = auth_state(&settings);
    let authenticator = Slot::install(&state)
        .await
        .expect("the key lookup installs");
    *state
        .virtual_key_auth
        .central_ports
        .alerts
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(harness.alerts);
    let failed = authenticator
        .authenticate("sk-not-a-real-key")
        .await
        .is_err();
    assert!(failed, "the unreachable database fails the key read");
    state.auth_key_lookup.tasks.close();
    state.auth_key_lookup.tasks.wait().await;
    harness.tasks.close();
    harness.tasks.wait().await;
    let calls = harness.service.calls();
    assert!(
        !calls.is_empty(),
        "the composed key reader reports its failure"
    );
    assert!(
        calls
            .iter()
            .all(|call| call.service == FailureService::Db && call.call_type == "get_data"),
        "unexpected key read calls"
    );
}

fn update_spend_failure() -> SpendLogFailureEvent {
    SpendLogFailureEvent {
        call_type: "update_spend",
        duration: Duration::from_millis(40),
        diagnostic: "[Non-Blocking]LiteLLM Prisma Client Exception - update spend logs: the key table is missing".to_owned(),
    }
}

#[tokio::test]
async fn spend_log_failure_reaches_the_db_alert() {
    let harness = alerts_with(vec![AlertType::DbExceptions]);
    let handle = DbFailureAlerts::default();
    *handle.alerts.lock().unwrap_or_else(PoisonError::into_inner) = Some(harness.alerts);
    let event = update_spend_failure();
    handle.emit(event.clone());
    harness.tasks.close();
    harness.tasks.wait().await;
    let calls = harness.service.calls();
    assert_eq!(calls.len(), 1);
    assert_db_call(
        &calls[0],
        "update_spend",
        &ExpectedCall {
            error: event.diagnostic,
            duration: event.duration,
        },
    );
}

#[tokio::test]
async fn spend_log_failure_without_alerts_sends_nothing() {
    let harness = alerts_with(vec![AlertType::DbExceptions]);
    let handle = DbFailureAlerts::default();
    handle.emit(update_spend_failure());
    harness.tasks.close();
    harness.tasks.wait().await;
    assert!(harness.service.calls().is_empty());
    assert!(
        handle
            .alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    );
}
