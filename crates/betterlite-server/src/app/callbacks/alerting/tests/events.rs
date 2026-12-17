use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_error::error::ErrorClass;
use betterlite_logging::outage_alerts::ports::OutageStore as _;

use super::super::events::metrics::{DailyMetricsCache, LoggedEvent};
use super::super::events::{FailedCall, SlackAlertingEvents, SuccessfulCall};
use super::super::outage::OutageCache;
use super::support::{
    API_BASE, DEPLOYMENT_ID, call_params, events, logging, no_router, queued, routers,
    upstream_error,
};
use crate::alerting::deployment_reports::deployment_metrics::{
    DailyReportCache as _, metric_keys, metric_number,
};
use crate::proxy_logging::state::values::update_values;
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingUpdate};

async fn latency(cache: &DailyMetricsCache, id: &str) -> Option<f64> {
    let keys = metric_keys(&[id.to_owned()]);
    cache
        .get(&keys.latency[0])
        .await
        .as_ref()
        .and_then(metric_number)
}

async fn failed_requests(cache: &DailyMetricsCache, id: &str) -> Option<f64> {
    let keys = metric_keys(&[id.to_owned()]);
    cache
        .get(&keys.failed[0])
        .await
        .as_ref()
        .and_then(metric_number)
}

fn metrics_of(logging: &ProxyLogging) -> DailyMetricsCache {
    DailyMetricsCache {
        cache: logging.internal_usage_cache(),
        event: LoggedEvent::Success,
    }
}

#[tokio::test]
async fn success_with_daily_reports_records_the_latency_per_output_token() {
    let logging = logging(vec![AlertType::DailyReports]);
    let params = call_params(DEPLOYMENT_ID);
    events(&logging, routers())
        .async_log_success_event(&SuccessfulCall {
            litellm_params: &params,
            start_time: 100.0_f64,
            end_time: 110.0_f64,
            completion_tokens: Some(4_i64),
        })
        .await;
    assert_eq!(
        latency(&metrics_of(&logging), DEPLOYMENT_ID).await,
        Some(2.5_f64)
    );
}

#[tokio::test]
async fn success_without_daily_reports_records_nothing() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    let params = call_params(DEPLOYMENT_ID);
    events(&logging, routers())
        .async_log_success_event(&SuccessfulCall {
            litellm_params: &params,
            start_time: 100.0_f64,
            end_time: 110.0_f64,
            completion_tokens: Some(4_i64),
        })
        .await;
    assert_eq!(latency(&metrics_of(&logging), DEPLOYMENT_ID).await, None);
}

#[tokio::test]
async fn success_without_a_model_info_id_records_under_the_empty_id() {
    let logging = logging(vec![AlertType::DailyReports]);
    let params = call_params(DEPLOYMENT_ID);
    let mut without_id = params.clone();
    without_id.shift_remove("model_info");
    events(&logging, routers())
        .async_log_success_event(&SuccessfulCall {
            litellm_params: &without_id,
            start_time: 100.0_f64,
            end_time: 103.0_f64,
            completion_tokens: None,
        })
        .await;
    assert_eq!(latency(&metrics_of(&logging), "").await, Some(3.0_f64));
}

#[tokio::test]
async fn alert_types_are_read_on_every_event() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    let events = events(&logging, routers());
    let params = call_params(DEPLOYMENT_ID);
    let call = SuccessfulCall {
        litellm_params: &params,
        start_time: 100.0_f64,
        end_time: 110.0_f64,
        completion_tokens: None,
    };
    events.async_log_success_event(&call).await;
    assert_eq!(latency(&metrics_of(&logging), DEPLOYMENT_ID).await, None);
    update_values(
        &logging,
        ProxyLoggingUpdate {
            alerting: None,
            alerting_threshold: None,
            alert_types: Some(vec![AlertType::DailyReports]),
            alerting_args: None,
            alert_to_webhook_url: None,
            alert_type_config: None,
            redis_cache: None,
        },
    )
    .unwrap();
    events.async_log_success_event(&call).await;
    assert_eq!(
        latency(&metrics_of(&logging), DEPLOYMENT_ID).await,
        Some(10.0_f64)
    );
}

#[tokio::test]
async fn failure_with_daily_reports_counts_the_failed_request() {
    let logging = logging(vec![AlertType::DailyReports]);
    let params = call_params(DEPLOYMENT_ID);
    let call = FailedCall {
        litellm_params: &params,
        exception: None,
    };
    let events = events(&logging, routers());
    events.async_log_failure_event(&call).await;
    events.async_log_failure_event(&call).await;
    let cache = metrics_of(&logging);
    assert_eq!(failed_requests(&cache, DEPLOYMENT_ID).await, Some(2.0_f64));
    assert_eq!(latency(&cache, DEPLOYMENT_ID).await, None);
}

#[tokio::test]
async fn failure_without_daily_reports_counts_nothing() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    let params = call_params(DEPLOYMENT_ID);
    events(&logging, routers())
        .async_log_failure_event(&FailedCall {
            litellm_params: &params,
            exception: None,
        })
        .await;
    assert_eq!(
        failed_requests(&metrics_of(&logging), DEPLOYMENT_ID).await,
        None
    );
}

#[tokio::test]
async fn failure_with_an_api_error_500_sends_a_minor_outage_alert_on_the_fifth_call() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    let events = events(&logging, routers());
    let params = call_params(DEPLOYMENT_ID);
    let exception = upstream_error(ErrorClass::InternalServer);
    let call = FailedCall {
        litellm_params: &params,
        exception: Some(&exception),
    };
    for _ in 0_u8..4_u8 {
        events.async_log_failure_event(&call).await;
    }
    assert!(queued(&logging).is_empty());
    events.async_log_failure_event(&call).await;
    let sent = queued(&logging);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, AlertType::OutageAlerts);
    for expected in ["Minor Service Outage", "`gpt-4o`", "`openai`", API_BASE] {
        assert!(
            sent[0].1.contains(expected),
            "{expected} is missing from {}",
            sent[0].1
        );
    }
}

async fn send_five_failures(events: &SlackAlertingEvents, exception: &ErrorClass) {
    let params = call_params(DEPLOYMENT_ID);
    let call = FailedCall {
        litellm_params: &params,
        exception: Some(exception),
    };
    for _ in 0_u8..5_u8 {
        events.async_log_failure_event(&call).await;
    }
}

#[tokio::test]
async fn failure_with_a_non_api_error_sends_nothing_and_counts_nothing() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    send_five_failures(
        &events(&logging, routers()),
        &upstream_error(ErrorClass::Unclassified),
    )
    .await;
    assert!(queued(&logging).is_empty());
    let store = OutageCache {
        cache: logging.internal_usage_cache(),
    };
    assert_eq!(store.get_outage_record(DEPLOYMENT_ID).await.unwrap(), None);
}

#[tokio::test]
async fn failure_without_outage_alerts_counts_nothing() {
    let logging = logging(vec![AlertType::DailyReports]);
    send_five_failures(
        &events(&logging, routers()),
        &upstream_error(ErrorClass::InternalServer),
    )
    .await;
    assert!(queued(&logging).is_empty());
    let store = OutageCache {
        cache: logging.internal_usage_cache(),
    };
    assert_eq!(store.get_outage_record(DEPLOYMENT_ID).await.unwrap(), None);
}

#[tokio::test]
async fn failure_without_a_router_takes_the_early_return() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    send_five_failures(
        &events(&logging, no_router()),
        &upstream_error(ErrorClass::InternalServer),
    )
    .await;
    assert!(queued(&logging).is_empty());
    let store = OutageCache {
        cache: logging.internal_usage_cache(),
    };
    assert_eq!(store.get_outage_record(DEPLOYMENT_ID).await.unwrap(), None);
}

#[tokio::test]
async fn failure_with_an_api_error_400_counts_nothing() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    send_five_failures(
        &events(&logging, routers()),
        &upstream_error(ErrorClass::UnsupportedParams),
    )
    .await;
    assert!(queued(&logging).is_empty());
}
