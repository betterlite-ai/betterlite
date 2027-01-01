use axum::http::{Method, StatusCode};
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use futures_util::future::join;
use indexmap::IndexMap;

use super::served::{ANSWER, CHAT_PATH, HELLO, Pace, Served, chat_config, send, served};
use super::support::{Captured, Webhook, flush, polled, reload_threshold, route_alerts};
use crate::proxy_logging::state::ProxyLoggingUpdate;
use crate::proxy_logging::state::values::update_values;
use crate::routes::tests::{empty_config, state_for};

// one second after the served clock's start, 22:13:21 UTC
const ONE_SECOND_LATER: f64 = 1_700_000_001.0_f64;
const HANGING_TEXT: &str = "Alert type: `llm_requests_hanging`\nLevel: `Medium`\nTimestamp: `22:13:21`\n\nMessage: `Requests are hanging - 0.25s+ request time`\nRequest Model: `parity-chat`\n";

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
    let reload = reloaded(Some(vec![AlertType::LlmExceptions]), None);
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

// while the provider holds the call: the hook's record task ends, the clock passes the reloaded threshold, and one check of a fresh snapshot sends the alert
async fn hanging_alert(served: &Served, provider: &Webhook, alerts: &Webhook, idle: usize) -> bool {
    assert!(provider.arrived(1_usize).await);
    let tasks = &served.logging_tasks;
    let recorded = polled(move || async move { (tasks.len() <= idle).then_some(()) }).await;
    assert!(
        recorded.is_some(),
        "the hanging request record never finished"
    );
    served.set_clock(ONE_SECOND_LATER, Pace::Held);
    let logging = &served.state.shared.proxy_logging;
    reload_threshold(logging, 0.25_f64);
    let check = logging.slack_alerting().snapshot().hanging_check;
    check.send_hanging_alerts().await;
    flush(logging).await;
    alerts.arrived(1_usize).await && alerts.count() == 1_usize
}

// the pre-call hook records the held chat request on the runtime's clock in a task on ProxyLogging's tracker
#[tokio::test]
async fn a_held_chat_request_alerts_as_hanging_with_the_reloaded_threshold() {
    let (provider, release) = Webhook::holding(ANSWER).await;
    let alerts = Webhook::start().await;
    let served = served(&chat_config(&provider), &[]).await;
    let logging = &served.state.shared.proxy_logging;
    let url = format!("{}/hanging", alerts.base);
    let hanging = [AlertType::LlmRequestsHanging];
    route_alerts(logging, hanging.to_vec(), &hanging, &url);
    let idle = served.logging_tasks.len();
    let held = async {
        let alerted = hanging_alert(&served, &provider, &alerts, idle).await;
        let _was_open = release.send_replace(true);
        alerted
    };
    let (answer, alerted) = join(send(&served, Method::POST, CHAT_PATH, HELLO), held).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert!(alerted, "the held request did not send exactly one alert");
    // an alerted request is marked, so a later check sends nothing more
    let check = logging.slack_alerting().snapshot().hanging_check;
    check.send_hanging_alerts().await;
    flush(logging).await;
    let posts = alerts.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/hanging");
    let text = &posts[0].text;
    assert!(text.starts_with(HANGING_TEXT), "{text}");
    let _provider = provider.finish(1_usize).await;
    served.shutdown().await;
}

#[tokio::test]
async fn a_reload_keeps_the_open_digest_and_flushes_it_on_the_new_interval() {
    let webhook = Webhook::start().await;
    let state = state_for(&empty_config());
    let logging = &state.shared.proxy_logging;
    let url = format!("{}/digest", webhook.base);
    let daily = [AlertType::DailyReports];
    route_alerts(logging, daily.to_vec(), &daily, &url);
    let day_long = r#"{"daily_reports": {"digest": true, "digest_interval": 86400}}"#;
    update_values(logging, reloaded(None, Some(day_long))).unwrap();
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
    let immediate = r#"{"daily_reports": {"digest": true, "digest_interval": 0}}"#;
    update_values(logging, reloaded(None, Some(immediate))).unwrap();
    delivery.flush_digest_buckets();
    let _report = delivery.async_send_batch().await;
    assert_two_report_digest(&webhook.finish(1_usize).await);
}

// the one digest post that counts both reports the open window held
fn assert_two_report_digest(posts: &[Captured]) {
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

// a config reload that changes general_settings.alert_types or alert_type_config, given as JSON
fn reloaded(
    alert_types: Option<Vec<AlertType>>,
    alert_type_config: Option<&str>,
) -> ProxyLoggingUpdate {
    ProxyLoggingUpdate {
        alerting: None,
        alerting_threshold: None,
        alert_types,
        alerting_args: None,
        alert_to_webhook_url: None,
        alert_type_config: alert_type_config.map(|config| serde_json::from_str(config).unwrap()),
        redis_cache: None,
    }
}
