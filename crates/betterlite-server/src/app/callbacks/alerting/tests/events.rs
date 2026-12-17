use std::collections::BTreeSet;

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_error::error::ErrorClass;
use betterlite_logging::outage_alerts::ports::OutageStore as _;

use super::super::events::metrics::{DailyMetricsCache, LoggedEvent};
use super::super::events::{FailedCall, SlackAlertingEvents, SuccessfulCall};
use super::super::outage::OutageCache;
use super::support::{
    API_BASE, DEPLOYMENT_ID, add_deployment, assert_mentions, events, logging, no_router, queued,
    routers, text_params, update, upstream_error,
};
use crate::alerting::deployment_reports::deployment_metrics::{
    DailyReportCache as _, metric_keys, metric_number,
};
use crate::proxy_logging::state::ProxyLogging;

// The deployment's daily latency and failed request count as the daily report reads them back.
struct Recorded {
    latency: Option<f64>,
    failed: Option<f64>,
}

async fn recorded(logging: &ProxyLogging, id: &str) -> Recorded {
    let cache = DailyMetricsCache {
        cache: logging.internal_usage_cache(),
        event: LoggedEvent::Success,
    };
    let keys = metric_keys(&[id.to_owned()]);
    let latency = cache.get(&keys.latency[0]).await;
    let failed = cache.get(&keys.failed[0]).await;
    Recorded {
        latency: latency.as_ref().and_then(metric_number),
        failed: failed.as_ref().and_then(metric_number),
    }
}

#[tokio::test]
async fn success_with_daily_reports_records_the_latency_per_output_token() {
    let logging = logging(vec![AlertType::DailyReports]);
    events(&logging, routers())
        .async_log_success_event(&SuccessfulCall {
            model_id: DEPLOYMENT_ID,
            start_time: 100.0_f64,
            end_time: 110.0_f64,
            completion_tokens: Some(4_i64),
        })
        .await;
    assert_eq!(
        recorded(&logging, DEPLOYMENT_ID).await.latency,
        Some(2.5_f64)
    );
}

#[tokio::test]
async fn success_without_daily_reports_records_nothing() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    events(&logging, routers())
        .async_log_success_event(&SuccessfulCall {
            model_id: DEPLOYMENT_ID,
            start_time: 100.0_f64,
            end_time: 110.0_f64,
            completion_tokens: Some(4_i64),
        })
        .await;
    assert_eq!(recorded(&logging, DEPLOYMENT_ID).await.latency, None);
}

#[tokio::test]
async fn alert_types_are_read_on_every_event() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    let events = events(&logging, routers());
    let call = SuccessfulCall {
        model_id: DEPLOYMENT_ID,
        start_time: 100.0_f64,
        end_time: 110.0_f64,
        completion_tokens: None,
    };
    events.async_log_success_event(&call).await;
    assert_eq!(recorded(&logging, DEPLOYMENT_ID).await.latency, None);
    update(&logging, vec![AlertType::DailyReports], None);
    events.async_log_success_event(&call).await;
    assert_eq!(
        recorded(&logging, DEPLOYMENT_ID).await.latency,
        Some(10.0_f64)
    );
}

#[tokio::test]
async fn failure_with_daily_reports_counts_the_failed_request() {
    let logging = logging(vec![AlertType::DailyReports]);
    let call = FailedCall {
        model_id: DEPLOYMENT_ID,
        exception: None,
    };
    let events = events(&logging, routers());
    events.async_log_failure_event(&call).await;
    events.async_log_failure_event(&call).await;
    let metrics = recorded(&logging, DEPLOYMENT_ID).await;
    assert_eq!(metrics.failed, Some(2.0_f64));
    assert_eq!(metrics.latency, None);
}

#[tokio::test]
async fn failure_without_daily_reports_counts_nothing() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    events(&logging, routers())
        .async_log_failure_event(&FailedCall {
            model_id: DEPLOYMENT_ID,
            exception: None,
        })
        .await;
    assert_eq!(recorded(&logging, DEPLOYMENT_ID).await.failed, None);
}

async fn send_failures(events: &SlackAlertingEvents, exception: &ErrorClass, count: u8) {
    let call = FailedCall {
        model_id: DEPLOYMENT_ID,
        exception: Some(exception),
    };
    for _ in 0_u8..count {
        events.async_log_failure_event(&call).await;
    }
}

#[tokio::test]
async fn failure_with_an_api_error_500_sends_a_minor_outage_alert_on_the_fifth_call() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    let events = events(&logging, routers());
    let exception = upstream_error(ErrorClass::InternalServer);
    send_failures(&events, &exception, 4_u8).await;
    assert!(queued(&logging).is_empty());
    send_failures(&events, &exception, 1_u8).await;
    let sent = queued(&logging);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, AlertType::OutageAlerts);
    assert_mentions(
        &sent[0].1,
        &[
            "Level: `Medium`",
            "Minor Service Outage",
            "`gpt-4o`",
            "`openai`",
            API_BASE,
        ],
    );
    assert!(!sent[0].1.contains("Alerting Metadata"), "{}", sent[0].1);
}

#[tokio::test]
async fn failure_with_an_api_error_503_sends_a_major_outage_alert_on_the_tenth_call() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    let events = events(&logging, routers());
    let exception = upstream_error(ErrorClass::ServiceUnavailable);
    send_failures(&events, &exception, 9_u8).await;
    assert_eq!(queued(&logging).len(), 1);
    send_failures(&events, &exception, 1_u8).await;
    let sent = queued(&logging);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].0, AlertType::OutageAlerts);
    assert_mentions(
        &sent[1].1,
        &["Level: `High`", "Major Service Outage", "`gpt-4o`"],
    );
    assert!(!sent[1].1.contains("Alerting Metadata"), "{}", sent[1].1);
}

#[tokio::test]
async fn failure_with_a_non_api_error_sends_nothing_and_counts_nothing() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    send_failures(
        &events(&logging, routers()),
        &upstream_error(ErrorClass::Unclassified),
        5_u8,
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
    send_failures(
        &events(&logging, routers()),
        &upstream_error(ErrorClass::InternalServer),
        5_u8,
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
    send_failures(
        &events(&logging, no_router()),
        &upstream_error(ErrorClass::InternalServer),
        5_u8,
    )
    .await;
    assert!(queued(&logging).is_empty());
    let store = OutageCache {
        cache: logging.internal_usage_cache(),
    };
    assert_eq!(store.get_outage_record(DEPLOYMENT_ID).await.unwrap(), None);
}

#[tokio::test]
async fn failure_with_region_outage_alerts_records_the_provider_region() {
    let logging = logging(vec![AlertType::RegionOutageAlerts]);
    let routers = routers();
    add_deployment(
        &routers,
        "regional-1",
        text_params(&[("model", "openai/gpt-4o"), ("region_name", "us-east-1")]),
    );
    let exception = upstream_error(ErrorClass::InternalServer);
    events(&logging, routers)
        .async_log_failure_event(&FailedCall {
            model_id: "regional-1",
            exception: Some(&exception),
        })
        .await;
    let store = OutageCache {
        cache: logging.internal_usage_cache(),
    };
    let record = store
        .get_region_outage_record("openaius-east-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.alerts, vec![500_i64]);
    assert_eq!(
        record.deployment_ids,
        BTreeSet::from(["regional-1".to_owned()])
    );
    assert_eq!(store.get_outage_record("regional-1").await.unwrap(), None);
}

#[tokio::test]
async fn failure_with_an_api_error_400_counts_nothing() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    send_failures(
        &events(&logging, routers()),
        &upstream_error(ErrorClass::UnsupportedParams),
        5_u8,
    )
    .await;
    assert!(queued(&logging).is_empty());
}
