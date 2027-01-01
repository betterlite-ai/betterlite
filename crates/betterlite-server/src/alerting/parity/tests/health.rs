use std::collections::BTreeMap;

use axum::http::{Method, StatusCode};
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_logging::alert_dispatch::destination::AlertDestination;

use super::served::{Served, send, served};
use super::support::{Webhook, route_alerts};
use crate::proxy_logging::state::ProxyLoggingUpdate;
use crate::proxy_logging::state::values::update_values;

const SLACK_ONLY: &str = "general_settings:\n  master_key: sk-parity-master\n  alerting: [slack]\n";
const SLACK_AND_TEAMS: &str =
    "general_settings:\n  master_key: sk-parity-master\n  alerting: [slack, ms_teams]\n";
const DAILY_TEXT: &str = "Alert type: `daily_reports`Daily Reports test alert";

// Slack and Teams on with daily_reports active, as the config's general_settings reach update_values
fn slack_and_teams(served: &Served, slack: RawWebhookUrl, digest: Option<&str>) {
    let update = ProxyLoggingUpdate {
        alerting: Some(vec![AlertDestination::Slack, AlertDestination::MsTeams]),
        alerting_threshold: None,
        alert_types: Some(vec![AlertType::DailyReports]),
        alerting_args: None,
        alert_to_webhook_url: Some(BTreeMap::from([(AlertType::DailyReports, slack)])),
        alert_type_config: digest.map(|config| serde_json::from_str(config).unwrap()),
        redis_cache: None,
    };
    update_values(&served.state.shared.proxy_logging, update).unwrap();
}

async fn flush(served: &Served) {
    let delivery = served
        .state
        .shared
        .proxy_logging
        .slack_alerting()
        .snapshot()
        .delivery;
    let _report = delivery.async_send_batch().await;
}

#[tokio::test]
async fn the_mounted_slack_probe_sends_the_daily_report_text() {
    let webhook = Webhook::start().await;
    let served = served(SLACK_ONLY, &[]).await;
    let daily = [AlertType::DailyReports];
    let url = format!("{}/slack-daily", webhook.base);
    route_alerts(
        &served.state.shared.proxy_logging,
        daily.to_vec(),
        &daily,
        &url,
    );
    let answer = send(&served, Method::GET, "/health/services?service=slack", "").await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert!(answer.text.contains("daily_reports"), "{}", answer.text);
    flush(&served).await;
    let posts = webhook.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/slack-daily");
    assert_eq!(posts[0].content_type.as_deref(), Some("application/json"));
    assert_eq!(posts[0].text, DAILY_TEXT);
}

// an empty Slack list still admits Teams, and the direct ms_teams probe posts its own card to the same URL
#[tokio::test]
async fn the_mounted_probes_post_the_batched_and_the_direct_teams_cards() {
    let webhook = Webhook::start().await;
    let teams = format!("{}/teams-daily", webhook.base);
    let served = served(SLACK_AND_TEAMS, &[("MS_TEAMS_WEBHOOK_URL", teams.as_str())]).await;
    slack_and_teams(&served, RawWebhookUrl::Multiple(Vec::new()), None);
    let slack = send(&served, Method::GET, "/health/services?service=slack", "").await;
    assert_eq!(slack.status, StatusCode::OK, "{}", slack.text);
    flush(&served).await;
    let direct = send(
        &served,
        Method::GET,
        "/health/services?service=ms_teams",
        "",
    )
    .await;
    assert_eq!(direct.status, StatusCode::OK, "{}", direct.text);
    let posts = webhook.finish(2_usize).await;
    assert_eq!(posts.len(), 2_usize, "{posts:?}");
    let batched = String::from_utf8(posts[0].body.clone()).unwrap();
    assert_eq!(posts[0].path, "/teams-daily");
    assert_eq!(posts[0].content_type.as_deref(), Some("application/json"));
    assert!(batched.contains("AdaptiveCard"), "{batched}");
    assert!(batched.contains("\"version\":\"1.4\""), "{batched}");
    assert!(batched.contains(DAILY_TEXT), "{batched}");
    let probe = String::from_utf8(posts[1].body.clone()).unwrap();
    assert_eq!(posts[1].path, "/teams-daily");
    assert!(
        probe.contains("This is a test MS Teams alert message"),
        "{probe}"
    );
}

// Teams is queued before the Slack digest takes the report, so the card leaves on the next flush and the digest waits
#[tokio::test]
async fn the_mounted_probe_sends_teams_first_and_holds_the_slack_digest() {
    let webhook = Webhook::start().await;
    let teams = format!("{}/teams-daily", webhook.base);
    let served = served(SLACK_AND_TEAMS, &[("MS_TEAMS_WEBHOOK_URL", teams.as_str())]).await;
    let slack = RawWebhookUrl::Single(format!("{}/slack-daily", webhook.base));
    let day_long = r#"{"daily_reports": {"digest": true, "digest_interval": 86400}}"#;
    slack_and_teams(&served, slack.clone(), Some(day_long));
    let answer = send(&served, Method::GET, "/health/services?service=slack", "").await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    let delivery = served
        .state
        .shared
        .proxy_logging
        .slack_alerting()
        .snapshot()
        .delivery;
    delivery.flush_digest_buckets();
    let _teams_report = delivery.async_send_batch().await;
    assert!(delivery.queue.pending().is_empty());
    let immediate = r#"{"daily_reports": {"digest": true, "digest_interval": 0}}"#;
    slack_and_teams(&served, slack, Some(immediate));
    delivery.flush_digest_buckets();
    let _digest_report = delivery.async_send_batch().await;
    let posts = webhook.finish(2_usize).await;
    assert_eq!(posts.len(), 2_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/teams-daily");
    assert_eq!(posts[1].path, "/slack-daily");
    let text = &posts[1].text;
    assert!(
        text.starts_with("Alert type: `daily_reports` (Digest)\nLevel: `Low`\nStart: `"),
        "{text}"
    );
    assert!(
        text.ends_with("\nCount: `1`\n\nMessage: Daily Reports test alert"),
        "{text}"
    );
}
