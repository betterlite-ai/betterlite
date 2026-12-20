use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_db::db_lifecycle::HealthFailureReporter as _;
use betterlite_db::db_lifecycle::health::HealthFailure;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use rstest::rstest;
use tokio_util::task::TaskTracker;

use super::super::failure_alerts::{FailureAlertInputs, fill_failure_alerts};
use super::super::install;
use super::support::{
    WEBHOOK_URL, alert_update, assert_mentions, capture_logs, configure, drain, logged_with,
    queued, slot, state_with,
};
use crate::failure_hook::ports::{AlertType as HookAlertType, AlertingClient};
use crate::proxy_logging::state::values::update_values;
use crate::state::ServerState;

fn health_failure() -> HealthFailure {
    HealthFailure {
        message: "connection refused".to_owned(),
        duration: Duration::from_millis(5_u64),
        traceback: String::new(),
    }
}

async fn report(state: &ServerState) {
    state.shared.failure_alerts.report(health_failure()).await;
    drain(state).await;
}

fn fill(state: &ServerState, environment: &BTreeMap<String, String>, tasks: &TaskTracker) {
    let inputs = FailureAlertInputs {
        logging: &state.shared.proxy_logging,
        environment,
        tasks,
        service_logging: None,
    };
    fill_failure_alerts(&state.shared.failure_alerts, inputs).unwrap();
}

#[tokio::test]
async fn a_filled_slot_sends_a_health_failure_to_the_webhook() {
    let state = state_with("");
    configure(&state.shared.proxy_logging, vec![AlertType::DbExceptions]);
    state.shared.failure_alerts.report(health_failure()).await;
    assert!(slot(&state).is_none());
    fill(&state, &BTreeMap::new(), &TaskTracker::new());
    report(&state).await;
    let sent = queued(&state.shared.proxy_logging);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, AlertType::DbExceptions);
    assert!(
        sent[0]
            .1
            .contains("DB read/write call failed: connection refused"),
        "{}",
        sent[0].1
    );
}

#[tokio::test]
async fn webhook_only_alerting_sends_no_db_failure_alert() {
    let state = state_with("");
    let logging = &state.shared.proxy_logging;
    let mut update = alert_update(
        Some(vec![AlertDestination::Webhook]),
        Some(vec![AlertType::DbExceptions]),
    );
    update.alert_to_webhook_url = Some(BTreeMap::from([(
        AlertType::DbExceptions,
        RawWebhookUrl::Single(WEBHOOK_URL.to_owned()),
    )]));
    update_values(logging, update).unwrap();
    install(&state).unwrap();
    report(&state).await;
    assert!(queued(logging).is_empty());
    assert_eq!(
        slot(&state).unwrap().alerting,
        Some(vec![AlertingClient::Webhook])
    );
}

#[tokio::test]
async fn install_fills_the_slot_over_the_server_values() {
    let state = state_with("");
    configure(&state.shared.proxy_logging, vec![AlertType::DbExceptions]);
    install(&state).unwrap();
    let alerts = slot(&state).unwrap();
    assert_eq!(alerts.alerting, Some(vec![AlertingClient::Slack]));
    assert_eq!(alerts.alert_types, [HookAlertType::DbExceptions]);
    assert!(alerts.email.is_none());
    assert!(alerts.sentry.is_none());
    report(&state).await;
    assert_eq!(queued(&state.shared.proxy_logging).len(), 1);
}

#[tokio::test]
async fn an_unset_alerting_still_fills_the_slot() {
    let state = state_with("");
    install(&state).unwrap();
    let alerts = slot(&state).unwrap();
    assert_eq!(alerts.alerting, None);
    assert_eq!(alerts.alerting_threshold, Duration::from_secs(300_u64));
}

#[tokio::test]
async fn adding_email_to_alerting_builds_a_new_proxy_alerts() {
    let state = state_with("");
    let logging = &state.shared.proxy_logging;
    configure(logging, vec![AlertType::DbExceptions]);
    install(&state).unwrap();
    let before = slot(&state).unwrap();
    let update = alert_update(
        Some(vec![AlertDestination::Slack, AlertDestination::Email]),
        None,
    );
    update_values(logging, update).unwrap();
    let after = slot(&state).unwrap();
    assert!(!Arc::ptr_eq(&before, &after));
    assert_eq!(
        after.alerting,
        Some(vec![AlertingClient::Slack, AlertingClient::Email])
    );
}

// register_alert_loggers returns early without slack or ms_teams, and the refill must still run
#[tokio::test]
async fn a_webhook_only_change_refills_the_slot() {
    let state = state_with("");
    install(&state).unwrap();
    let update = alert_update(Some(vec![AlertDestination::Webhook]), None);
    update_values(&state.shared.proxy_logging, update).unwrap();
    assert_eq!(
        slot(&state).unwrap().alerting,
        Some(vec![AlertingClient::Webhook])
    );
}

#[tokio::test]
async fn alert_types_without_db_exceptions_stop_the_next_health_failure() {
    let state = state_with("");
    let logging = &state.shared.proxy_logging;
    configure(logging, vec![AlertType::DbExceptions]);
    install(&state).unwrap();
    update_values(
        logging,
        alert_update(None, Some(vec![AlertType::LlmExceptions])),
    )
    .unwrap();
    report(&state).await;
    assert!(queued(logging).is_empty());
}

#[rstest]
#[case::seconds(42.0_f64, Duration::from_secs(42_u64))]
#[case::negative_counts_as_zero(-1.0_f64, Duration::ZERO)]
#[case::infinite_is_the_longest(f64::INFINITY, Duration::MAX)]
#[tokio::test]
async fn a_threshold_change_builds_a_new_proxy_alerts(
    #[case] seconds: f64,
    #[case] expected: Duration,
) {
    let state = state_with("");
    let logging = &state.shared.proxy_logging;
    install(&state).unwrap();
    let before = slot(&state).unwrap();
    let mut update = alert_update(None, None);
    update.alerting_threshold = Some(seconds);
    update_values(logging, update).unwrap();
    let after = slot(&state).unwrap();
    assert!(!Arc::ptr_eq(&before, &after));
    assert_eq!(after.alerting_threshold, expected);
}

#[tokio::test]
async fn an_update_without_an_alert_field_keeps_the_same_proxy_alerts() {
    let state = state_with("");
    let logging = &state.shared.proxy_logging;
    configure(logging, vec![AlertType::DbExceptions]);
    install(&state).unwrap();
    let before = slot(&state).unwrap();
    let mut update = alert_update(None, None);
    update.alert_to_webhook_url = Some(BTreeMap::from([(
        AlertType::LlmExceptions,
        RawWebhookUrl::Single(WEBHOOK_URL.to_owned()),
    )]));
    update_values(logging, update).unwrap();
    assert!(Arc::ptr_eq(&before, &slot(&state).unwrap()));
}

#[tokio::test]
async fn the_proxy_base_url_comes_from_the_environment() {
    let state = state_with("");
    let environment = BTreeMap::from([(
        "PROXY_BASE_URL".to_owned(),
        "https://proxy.example".to_owned(),
    )]);
    fill(&state, &environment, &TaskTracker::new());
    assert_eq!(
        slot(&state).unwrap().proxy_base_url.as_deref(),
        Some("https://proxy.example")
    );
    let empty = BTreeMap::from([("PROXY_BASE_URL".to_owned(), String::new())]);
    fill(&state, &empty, &TaskTracker::new());
    assert_eq!(slot(&state).unwrap().proxy_base_url, None);
}

#[tokio::test]
async fn install_keeps_the_tracker_the_lifespan_filled_the_slot_with() {
    let state = state_with("");
    let lifespan = TaskTracker::new();
    fill(&state, &BTreeMap::new(), &lifespan);
    install(&state).unwrap();
    assert!(lifespan.close());
    assert!(slot(&state).unwrap().tasks.is_closed());
}

#[tokio::test]
async fn an_installed_slot_sends_the_db_failure_to_the_service_callbacks() {
    let state = state_with("");
    configure(&state.shared.proxy_logging, vec![AlertType::DbExceptions]);
    install(&state).unwrap();
    let (logs, _guard) = capture_logs();
    report(&state).await;
    let logged = logged_with(&logs, "service event").await;
    assert_mentions(
        &logged,
        &[
            "service event",
            "postgres",
            "call_type=health_check",
            "is_error=true",
            "connection refused",
        ],
    );
}
