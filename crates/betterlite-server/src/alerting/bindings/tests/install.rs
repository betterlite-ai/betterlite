use std::sync::Arc;

use betterlite_config::sections::alert_settings::types::AlertType;
use indexmap::IndexMap;

use super::super::callback::{LATENCY_CALLBACK_NAME, METRICS_CALLBACK_NAME};
use super::super::install;
use super::support::{
    alert_update, configure, event, handles, payload, registered, slot, started_with, state_with,
};
use crate::app::callbacks;
use crate::proxy_logging::state::values::update_values;

#[tokio::test]
async fn callbacks_start_installs_the_alert_loggers() {
    let state = started_with("").await;
    let logging = &state.shared.proxy_logging;
    configure(logging, vec![AlertType::DailyReports]);
    callbacks::start(&state).await.unwrap();
    let installed = handles(logging);
    assert_eq!(
        installed.metrics.unwrap().callback_name(),
        METRICS_CALLBACK_NAME
    );
    assert_eq!(
        installed.latency.unwrap().callback_name(),
        LATENCY_CALLBACK_NAME
    );
    assert!(installed.refill.is_some());
    let active = registered(logging);
    assert!(active.metrics.is_some());
    assert!(active.latency.is_some());
    assert!(slot(&state).is_some());
}

#[tokio::test]
async fn install_without_a_digest_alert_type_registers_only_the_latency_logger() {
    let state = state_with("");
    let logging = &state.shared.proxy_logging;
    configure(logging, vec![AlertType::LlmTooSlow]);
    install(&state).unwrap();
    let active = registered(logging);
    assert!(active.metrics.is_none());
    assert!(active.latency.is_some());
}

#[tokio::test]
async fn a_second_install_keeps_the_first_handles() {
    let state = state_with("");
    let logging = &state.shared.proxy_logging;
    configure(logging, vec![AlertType::DailyReports]);
    install(&state).unwrap();
    let first = handles(logging);
    install(&state).unwrap();
    configure(logging, vec![AlertType::OutageAlerts]);
    let second = handles(logging);
    assert!(Arc::ptr_eq(
        first.metrics.as_ref().unwrap(),
        second.metrics.as_ref().unwrap()
    ));
    assert!(Arc::ptr_eq(
        first.latency.as_ref().unwrap(),
        second.latency.as_ref().unwrap()
    ));
    assert!(Arc::ptr_eq(
        first.refill.as_ref().unwrap(),
        second.refill.as_ref().unwrap()
    ));
    let active = registered(logging);
    assert!(Arc::ptr_eq(
        active.metrics.as_ref().unwrap(),
        first.metrics.as_ref().unwrap()
    ));
}

#[tokio::test]
async fn reload_registers_the_installed_handles_once_alerting_is_set() {
    let state = state_with("");
    let logging = &state.shared.proxy_logging;
    install(&state).unwrap();
    assert!(registered(logging).latency.is_none());
    configure(logging, vec![AlertType::DailyReports]);
    let active = registered(logging);
    let installed = handles(logging);
    assert!(Arc::ptr_eq(
        active.latency.as_ref().unwrap(),
        installed.latency.as_ref().unwrap()
    ));
    assert!(Arc::ptr_eq(
        active.metrics.as_ref().unwrap(),
        installed.metrics.as_ref().unwrap()
    ));
}

#[tokio::test]
async fn dropping_the_state_releases_the_adapters() {
    let state = state_with("");
    let logging = Arc::clone(&state.shared.proxy_logging);
    configure(&logging, vec![AlertType::DailyReports]);
    install(&state).unwrap();
    let released = Arc::downgrade(&state);
    drop(state);
    assert!(released.upgrade().is_none());
    let installed = handles(&logging);
    let metrics = installed.metrics.unwrap();
    metrics
        .async_log_success_event(event(payload(), IndexMap::new()))
        .await
        .unwrap();
    metrics
        .async_log_failure_event(event(payload(), IndexMap::new()))
        .await
        .unwrap();
    installed
        .latency
        .unwrap()
        .async_log_success_event(event(payload(), IndexMap::new()))
        .await
        .unwrap();
    installed.refill.unwrap().refill();
    let update = alert_update(None, Some(vec![AlertType::DbExceptions]));
    update_values(&logging, update).unwrap();
}
