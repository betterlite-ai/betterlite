use std::time::Duration;

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use tokio::time::sleep;

use super::support::{Webhook, route_alerts};
use crate::proxy_logging::state::ProxyLoggingUpdate;
use crate::proxy_logging::state::values::update_values;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn a_reload_keeps_the_queued_report_and_drops_the_type_it_turned_off() {
    let webhook = Webhook::start().await;
    let state = state_for(&empty_config());
    let logging = &state.shared.proxy_logging;
    let url = format!("{}/slack-daily", webhook.base);
    let daily = [AlertType::DailyReports];
    route_alerts(logging, daily.to_vec(), &daily, &url);
    let runtime = logging.slack_alerting();
    let empty = IndexMap::new();
    let mut report = Alert {
        message: "Daily Reports test alert",
        level: AlertLevel::Low,
        alert_type: AlertType::DailyReports,
        alerting_metadata: &empty,
        user_info: None,
        request_model: None,
        api_base: None,
        kwargs: &empty,
    };
    runtime.send_alert(report).await.unwrap();
    let reload = ProxyLoggingUpdate {
        alerting: None,
        alerting_threshold: None,
        alert_types: Some(vec![AlertType::LlmExceptions]),
        alerting_args: None,
        alert_to_webhook_url: None,
        alert_type_config: None,
        redis_cache: None,
    };
    update_values(logging, reload).unwrap();
    report.message = "a report sent after the reload";
    runtime.send_alert(report).await.unwrap();
    let _report = runtime.snapshot().delivery.async_send_batch().await;
    let posts = webhook.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/slack-daily");
    assert_eq!(posts[0].content_type.as_deref(), Some("application/json"));
    assert_eq!(
        posts[0].text,
        "Alert type: `daily_reports`Daily Reports test alert"
    );
}

#[tokio::test]
async fn a_tracked_hanging_request_alerts_with_the_reloaded_threshold() {
    let webhook = Webhook::start().await;
    let state = state_for(&empty_config());
    let logging = &state.shared.proxy_logging;
    let url = format!("{}/hanging", webhook.base);
    let hanging = [AlertType::LlmRequestsHanging];
    route_alerts(logging, hanging.to_vec(), &hanging, &url);
    let runtime = logging.slack_alerting();
    let request = IndexMap::from([
        ("model".to_owned(), Json::Text("gpt-4o".to_owned())),
        (
            "litellm_call_id".to_owned(),
            Json::Text("hanging-call-1".to_owned()),
        ),
    ]);
    let check = runtime.snapshot().hanging_check;
    check.add_hanging_request(Some(&request)).await.unwrap();
    // the 300 second default keeps a request this young out of the alert
    check.send_hanging_alerts().await;
    assert!(runtime.snapshot().delivery.queue.pending().is_empty());
    let reload = ProxyLoggingUpdate {
        alerting: None,
        alerting_threshold: Some(0.25_f64),
        alert_types: None,
        alerting_args: None,
        alert_to_webhook_url: None,
        alert_type_config: None,
        redis_cache: None,
    };
    update_values(logging, reload).unwrap();
    sleep(Duration::from_millis(400_u64)).await;
    runtime.snapshot().hanging_check.send_hanging_alerts().await;
    let _report = runtime.snapshot().delivery.async_send_batch().await;
    let posts = webhook.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/hanging");
    let text = &posts[0].text;
    assert!(
        text.starts_with("Alert type: `llm_requests_hanging`\nLevel: `Medium`\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "Message: `Requests are hanging - 0.25s+ request time`\nRequest Model: `gpt-4o`\n"
        ),
        "{text}"
    );
}

#[tokio::test]
async fn a_reload_keeps_the_open_digest_and_flushes_it_on_the_new_interval() {
    let webhook = Webhook::start().await;
    let state = state_for(&empty_config());
    let logging = &state.shared.proxy_logging;
    let url = format!("{}/digest", webhook.base);
    let daily = [AlertType::DailyReports];
    route_alerts(logging, daily.to_vec(), &daily, &url);
    let day_long = ProxyLoggingUpdate {
        alerting: None,
        alerting_threshold: None,
        alert_types: None,
        alerting_args: None,
        alert_to_webhook_url: None,
        alert_type_config: Some(
            serde_json::from_str(
                r#"{"daily_reports": {"digest": true, "digest_interval": 86400}}"#,
            )
            .unwrap(),
        ),
        redis_cache: None,
    };
    update_values(logging, day_long).unwrap();
    let runtime = logging.slack_alerting();
    let empty = IndexMap::new();
    let report = Alert {
        message: "Daily Reports test alert",
        level: AlertLevel::Low,
        alert_type: AlertType::DailyReports,
        alerting_metadata: &empty,
        user_info: None,
        request_model: None,
        api_base: None,
        kwargs: &empty,
    };
    runtime.send_alert(report).await.unwrap();
    runtime.send_alert(report).await.unwrap();
    let delivery = runtime.snapshot().delivery;
    delivery.flush_digest_buckets();
    assert!(delivery.queue.pending().is_empty());
    let immediate = ProxyLoggingUpdate {
        alerting: None,
        alerting_threshold: None,
        alert_types: None,
        alerting_args: None,
        alert_to_webhook_url: None,
        alert_type_config: Some(
            serde_json::from_str(r#"{"daily_reports": {"digest": true, "digest_interval": 0}}"#)
                .unwrap(),
        ),
        redis_cache: None,
    };
    update_values(logging, immediate).unwrap();
    delivery.flush_digest_buckets();
    let _report = delivery.async_send_batch().await;
    let posts = webhook.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/digest");
    let text = &posts[0].text;
    assert!(
        text.starts_with("Alert type: `daily_reports` (Digest)\nLevel: `Low`\nStart: `"),
        "{text}"
    );
    assert!(
        text.ends_with("\nCount: `2`\n\nMessage: Daily Reports test alert"),
        "{text}"
    );
}
