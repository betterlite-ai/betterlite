use std::sync::{Arc, RwLock};

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::logging_failure::callbacks::FailureCallbacks;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::super::callback::{LATENCY_CALLBACK_NAME, METRICS_CALLBACK_NAME};
use super::super::install;
use super::support::{
    DEPLOYMENT_ID, alert_update, assert_mentions, configure, event, failed_payload, payload,
    queued, registered, state_with,
};
use crate::alerting::deployment_reports::deployment_metrics::{
    DailyReportCache as _, metric_keys, metric_number,
};
use crate::app::callbacks::alerting::events::metrics::{DailyMetricsCache, LoggedEvent};
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::state::values::update_values;
use crate::state::ServerState;

const REDACTION_YAML: &str = "
litellm_settings:
  turn_off_message_logging: true
";

fn identity(name: &str) -> CallbackIdentity {
    CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    }
}

// proxy_server's lists: SlackAlerting in litellm.callbacks, the bound latency method in success_callback
fn registry_for(logging: &ProxyLogging) -> CallbackRegistry {
    let active = registered(logging);
    let mut registry = CallbackRegistry::new(30_usize);
    // the metrics logger is only installed with a digest alert type
    if let Some(metrics) = active.metrics {
        let registration = registry.register(
            identity(METRICS_CALLBACK_NAME),
            CallbackSink::Logger(metrics),
            CallbackList::Callbacks,
        );
        assert_eq!(registration, Registration::Registered);
    }
    let latency = registry.register(
        identity(LATENCY_CALLBACK_NAME),
        CallbackSink::Logger(active.latency.unwrap()),
        CallbackList::Success,
    );
    assert_eq!(latency, Registration::Registered);
    registry
}

fn installed(
    extra_yaml: &str,
    alert_types: Vec<AlertType>,
) -> (Arc<ServerState>, CallbackRegistry) {
    let state = state_with(extra_yaml);
    configure(&state.shared.proxy_logging, alert_types);
    install(&state).unwrap();
    let registry = registry_for(&state.shared.proxy_logging);
    (state, registry)
}

fn names(loggers: &[Arc<dyn CallbackLogger>]) -> Vec<String> {
    loggers
        .iter()
        .map(|logger| logger.callback_name().to_owned())
        .collect()
}

async fn recorded_latency(logging: &ProxyLogging) -> Option<f64> {
    let cache = DailyMetricsCache {
        cache: logging.internal_usage_cache(),
        event: LoggedEvent::Success,
    };
    let keys = metric_keys(&[DEPLOYMENT_ID.to_owned()]);
    cache
        .get(&keys.latency[0])
        .await
        .as_ref()
        .and_then(metric_number)
}

async fn deliver_success(registry: &CallbackRegistry, logged: Arc<LoggerEvent>) {
    for logger in registry.loggers(CallbackPhase::Success) {
        logger
            .async_log_success_event(Arc::clone(&logged))
            .await
            .unwrap();
    }
}

async fn deliver_stream_chunk(registry: &CallbackRegistry, chunk: Arc<LoggerEvent>) {
    for logger in registry.loggers(CallbackPhase::Stream) {
        logger
            .async_log_stream_event(Arc::clone(&chunk))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn the_registry_keeps_both_callback_names_and_neither_is_slack() {
    let (_state, registry) = installed("", vec![AlertType::DailyReports]);
    let success = names(&registry.loggers(CallbackPhase::Success));
    assert_eq!(success, [METRICS_CALLBACK_NAME, LATENCY_CALLBACK_NAME]);
    assert_eq!(METRICS_CALLBACK_NAME, "SlackAlerting");
    assert_eq!(LATENCY_CALLBACK_NAME, "response_taking_too_long_callback");
    let locked = RwLock::new(registry);
    let failure = FailureCallbacks {
        registry: &locked,
        dynamic: None,
    };
    assert_eq!(names(&failure.async_loggers()), [METRICS_CALLBACK_NAME]);
    assert!(!success.iter().any(|name| name == "slack"));
}

#[tokio::test]
async fn a_completed_success_reaches_the_daily_metrics_once() {
    let (state, registry) = installed("", vec![AlertType::DailyReports]);
    deliver_success(&registry, event(payload(), IndexMap::new())).await;
    let logging = &state.shared.proxy_logging;
    assert_eq!(recorded_latency(logging).await, Some(2.5_f64));
    assert!(queued(logging).is_empty());
}

#[tokio::test]
async fn a_success_that_is_no_model_response_records_the_whole_latency() {
    let (state, registry) = installed("", vec![AlertType::DailyReports]);
    let mut embedding = payload();
    embedding.call_type = "aembedding".to_owned();
    deliver_success(&registry, event(embedding, IndexMap::new())).await;
    assert_eq!(
        recorded_latency(&state.shared.proxy_logging).await,
        Some(10.0_f64)
    );
}

#[tokio::test]
async fn a_stream_chunk_reaches_neither_alert_method() {
    let (state, registry) = installed("", vec![AlertType::DailyReports, AlertType::LlmTooSlow]);
    let logging = &state.shared.proxy_logging;
    let mut update = alert_update(None, None);
    update.alerting_threshold = Some(1.0_f64);
    update_values(logging, update).unwrap();
    assert_eq!(registry.loggers(CallbackPhase::Stream).len(), 2);
    deliver_stream_chunk(&registry, event(payload(), IndexMap::new())).await;
    assert_eq!(recorded_latency(logging).await, None);
    assert!(queued(logging).is_empty());
}

async fn deliver_failures(registry: CallbackRegistry, class: &str, code: &str) {
    let locked = RwLock::new(registry);
    let failure = FailureCallbacks {
        registry: &locked,
        dynamic: None,
    };
    let logged = event(failed_payload(class, code), IndexMap::new());
    for _ in 0_u8..5_u8 {
        for logger in failure.async_loggers() {
            logger
                .async_log_failure_event(Arc::clone(&logged))
                .await
                .unwrap();
        }
    }
}

// error_code is the body's code when one is set, so a class with a fixed status keeps it whatever the code reads
#[rstest]
#[case::proxy_exception_with_a_numeric_code("ProxyException", "500", 0_usize)]
#[case::internal_server_error_with_a_text_code("InternalServerError", "server_error", 1_usize)]
#[case::bad_gateway_with_a_text_code("BadGatewayError", "bad_gateway", 1_usize)]
#[case::api_error_with_a_numeric_code("APIError", "503", 1_usize)]
#[case::api_error_with_a_text_code("APIError", "server_error", 0_usize)]
#[case::timeout_without_a_numeric_code("Timeout", "timeout", 1_usize)]
#[case::mid_stream_fallback_without_a_numeric_code("MidStreamFallbackError", "fallback", 1_usize)]
#[case::bad_request_below_the_outage_statuses("BadRequestError", "500", 0_usize)]
#[case::internal_server_error_keeps_its_status_over_a_numeric_code(
    "InternalServerError",
    "429",
    1_usize
)]
#[case::service_unavailable_with_a_text_code("ServiceUnavailableError", "unavailable", 1_usize)]
#[case::api_connection_error_with_a_text_code("APIConnectionError", "connection_error", 1_usize)]
#[case::timeout_with_a_numeric_code_below_the_outage_statuses("Timeout", "404", 0_usize)]
#[case::mid_stream_fallback_with_a_numeric_code_below_the_outage_statuses(
    "MidStreamFallbackError",
    "404",
    0_usize
)]
#[case::mock_exception_with_a_numeric_code("MockException", "500", 1_usize)]
#[tokio::test]
async fn a_provider_failure_counts_toward_an_outage_and_a_proxy_failure_does_not(
    #[case] class: &str,
    #[case] code: &str,
    #[case] alerts: usize,
) {
    let (state, registry) = installed("", vec![AlertType::OutageAlerts]);
    deliver_failures(registry, class, code).await;
    let sent = queued(&state.shared.proxy_logging);
    assert_eq!(sent.len(), alerts);
    assert!(
        sent.iter()
            .all(|(alert_type, _text)| *alert_type == AlertType::OutageAlerts)
    );
}

fn slow_event() -> Arc<LoggerEvent> {
    let mut slow = payload();
    slow.messages = Some(Json::Text("the private prompt".to_owned()));
    slow.api_base = "https://slow.example/v1".to_owned();
    let metadata = IndexMap::from([
        (
            "user_api_key_alias".to_owned(),
            Json::Text("key-a".to_owned()),
        ),
        (
            "user_api_key_team_alias".to_owned(),
            Json::Text("team-a".to_owned()),
        ),
    ]);
    event(slow, metadata)
}

async fn slow_alerts(extra_yaml: &str) -> Vec<String> {
    let (state, registry) = installed(extra_yaml, vec![AlertType::LlmTooSlow]);
    let logging = &state.shared.proxy_logging;
    deliver_success(&registry, slow_event()).await;
    assert!(queued(logging).is_empty());
    let mut update = alert_update(None, None);
    update.alerting_threshold = Some(5.0_f64);
    update_values(logging, update).unwrap();
    deliver_success(&registry, slow_event()).await;
    queued(logging)
        .into_iter()
        .map(|(alert_type, text)| {
            assert_eq!(alert_type, AlertType::LlmTooSlow);
            text
        })
        .collect()
}

#[tokio::test]
async fn a_slow_success_alerts_with_redacted_messages_after_a_threshold_reload() {
    let sent = slow_alerts(REDACTION_YAML).await;
    assert_eq!(sent.len(), 1);
    assert_mentions(
        &sent[0],
        &[
            "Responses are slow - 10.0s response time > Alerting threshold: 5.0s",
            "Request Model: `gpt-4o`",
            "API Base: `https://slow.example/v1`",
            "Messages: `Message not logged. litellm.redact_messages_in_exceptions=True`",
            "Key Name: `key-a`",
            "Team: `team-a`",
        ],
    );
    assert!(!sent[0].contains("the private prompt"));
}

#[tokio::test]
async fn a_slow_success_shows_the_messages_when_logging_keeps_them() {
    let sent = slow_alerts("").await;
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].contains("Messages: `the private prompt`"),
        "{}",
        sent[0]
    );
}
