use std::time::Duration;

use axum::http::{Method, StatusCode};
use betterlite_config::sections::alert_settings::types::AlertType;
use tokio::time::{sleep, timeout};

use super::served::{Served, queued_alert, send, served};
use super::support::{Webhook, route_alerts};
use crate::alerting::deployment_reports::deployment_metrics::{
    DailyReportCache as _, metric_keys, metric_number,
};
use crate::app::callbacks::alerting::events::metrics::{DailyMetricsCache, LoggedEvent};
use crate::proxy_logging::state::ProxyLoggingUpdate;
use crate::proxy_logging::state::values::update_values;

const DEPLOYMENT_ID: &str = "parity-deployment";
const CHAT_PATH: &str = "/v1/chat/completions";
const HELLO: &str =
    r#"{"model":"parity-chat","messages":[{"role":"user","content":"Say hello."}]}"#;
const ANSWER: &str = r#"{"id":"chatcmpl-parity","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hello."},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
const OUTAGE: &str =
    r#"{"error":{"message":"the provider is down","type":"server_error","code":"500"}}"#;
const METRICS_WAIT: Duration = Duration::from_secs(5_u64);

// one deployment behind the provider fixture; a single deployment group never cools down
fn chat_config(provider: &Webhook) -> String {
    format!(
        "general_settings:\n  master_key: sk-parity-master\n  alerting: [slack]\nmodel_list:\n  - model_name: parity-chat\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {}/v1\n      api_key: provider-key\n    model_info:\n      id: {DEPLOYMENT_ID}\nrouter_settings:\n  num_retries: 0\n",
        provider.base
    )
}

async fn latency_metric(served: &Served) -> Option<f64> {
    let cache = DailyMetricsCache {
        cache: served.state.shared.proxy_logging.internal_usage_cache(),
        event: LoggedEvent::Success,
    };
    let keys = metric_keys(&[DEPLOYMENT_ID.to_owned()]);
    cache
        .get(&keys.latency[0])
        .await
        .as_ref()
        .and_then(metric_number)
}

// the success loggers run after the response, so the metric is read once the dispatch wrote it
async fn settled_latency(served: &Served) -> f64 {
    timeout(METRICS_WAIT, async {
        loop {
            if let Some(latency) = latency_metric(served).await {
                break latency;
            }
            sleep(Duration::from_millis(10_u64)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_served_success_updates_the_daily_metrics_and_sends_nothing() {
    let provider = Webhook::answering(StatusCode::OK, ANSWER).await;
    let alerts = Webhook::start().await;
    let served = served(&chat_config(&provider), &[]).await;
    let daily = [AlertType::DailyReports];
    let url = format!("{}/daily", alerts.base);
    route_alerts(
        &served.state.shared.proxy_logging,
        daily.to_vec(),
        &daily,
        &url,
    );
    let answer = send(&served, Method::POST, CHAT_PATH, HELLO).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    let latency = settled_latency(&served).await;
    assert!(latency >= 0.0_f64, "{latency}");
    let failed = DailyMetricsCache {
        cache: served.state.shared.proxy_logging.internal_usage_cache(),
        event: LoggedEvent::Failure,
    };
    let keys = metric_keys(&[DEPLOYMENT_ID.to_owned()]);
    assert_eq!(failed.get(&keys.failed[0]).await, None);
    assert_eq!(provider.finish(1_usize).await.len(), 1_usize);
    assert!(alerts.finish(0_usize).await.is_empty());
}

#[tokio::test]
async fn the_fifth_provider_500_queues_the_outage_alert() {
    let provider = Webhook::answering(StatusCode::INTERNAL_SERVER_ERROR, OUTAGE).await;
    let alerts = Webhook::start().await;
    let served = served(&chat_config(&provider), &[]).await;
    let outage = [AlertType::OutageAlerts];
    let url = format!("{}/outage", alerts.base);
    route_alerts(
        &served.state.shared.proxy_logging,
        outage.to_vec(),
        &outage,
        &url,
    );
    for _ in 0_u8..5_u8 {
        let answer = send(&served, Method::POST, CHAT_PATH, HELLO).await;
        assert_eq!(
            answer.status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{}",
            answer.text
        );
    }
    queued_alert(&served, AlertType::OutageAlerts).await;
    let delivery = served
        .state
        .shared
        .proxy_logging
        .slack_alerting()
        .snapshot()
        .delivery;
    let _report = delivery.async_send_batch().await;
    let posts = alerts.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/outage");
    assert!(
        posts[0].text.contains("Minor Service Outage"),
        "{}",
        posts[0].text
    );
    let _provider = provider.finish(5_usize).await;
}

// the latency logger reads the runtime's threshold per call, so a reload below the call's latency alerts the next one
#[tokio::test]
async fn a_slow_response_alerts_with_the_reloaded_threshold() {
    let provider = Webhook::answering(StatusCode::OK, ANSWER).await;
    let alerts = Webhook::start().await;
    let served = served(&chat_config(&provider), &[]).await;
    let logging = &served.state.shared.proxy_logging;
    let watched = [AlertType::DailyReports, AlertType::LlmTooSlow];
    let url = format!("{}/slow", alerts.base);
    route_alerts(logging, watched.to_vec(), &watched, &url);
    let first = send(&served, Method::POST, CHAT_PATH, HELLO).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    let _latency = settled_latency(&served).await;
    let delivery = logging.slack_alerting().snapshot().delivery;
    assert!(delivery.queue.pending().is_empty());
    let reload = ProxyLoggingUpdate {
        alerting: None,
        alerting_threshold: Some(0.0_f64),
        alert_types: None,
        alerting_args: None,
        alert_to_webhook_url: None,
        alert_type_config: None,
        redis_cache: None,
    };
    update_values(logging, reload).unwrap();
    let second = send(&served, Method::POST, CHAT_PATH, HELLO).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text);
    queued_alert(&served, AlertType::LlmTooSlow).await;
    let _report = delivery.async_send_batch().await;
    let posts = alerts.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    let text = &posts[0].text;
    assert!(text.starts_with("Alert type: `llm_too_slow`"), "{text}");
    assert!(text.contains("Responses are slow - "), "{text}");
    let _provider = provider.finish(2_usize).await;
}
