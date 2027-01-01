use std::collections::BTreeMap;
use std::ops::Sub as _;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use serde::Deserialize;
use tokio::time::{advance, sleep};

use super::served::{FLUSH_ROUNDS, Pace, START, START_TIMESTAMP, Served, send, served};
use super::support::{Captured, Webhook, flush, route_alerts};
use crate::proxy_logging::state::ProxyLoggingUpdate;
use crate::proxy_logging::state::values::update_values;

const SLACK_ONLY: &str = "general_settings:\n  master_key: sk-parity-master\n  alerting: [slack]\n";
const SLACK_AND_TEAMS: &str =
    "general_settings:\n  master_key: sk-parity-master\n  alerting: [slack, ms_teams]\n";
const DAILY_TEXT: &str = "Alert type: `daily_reports`Daily Reports test alert";
// one second before and half a second past the end of a day-long digest window opened at START, and the round after that one
const BEFORE_DEADLINE: f64 = 1_700_086_399.0_f64;
const PAST_DEADLINE: f64 = 1_700_086_400.5_f64;
const NEXT_ROUND: f64 = 1_700_086_401.5_f64;

#[derive(Debug, Deserialize, PartialEq)]
struct TeamsMessage {
    #[serde(rename = "type")]
    kind: String,
    attachments: Vec<TeamsAttachment>,
}

#[derive(Debug, Deserialize, PartialEq)]
struct TeamsAttachment {
    #[serde(rename = "contentType")]
    content_type: String,
    content: TeamsCard,
}

#[derive(Debug, Deserialize, PartialEq)]
struct TeamsCard {
    #[serde(rename = "type")]
    kind: String,
    version: String,
    body: Vec<TeamsBlock>,
}

#[derive(Debug, Deserialize, PartialEq)]
struct TeamsBlock {
    #[serde(rename = "type")]
    kind: String,
    text: String,
    wrap: bool,
}

// the card LiteLLM's MS Teams payload wraps one text in
fn teams_card(text: &str) -> TeamsMessage {
    TeamsMessage {
        kind: "message".to_owned(),
        attachments: vec![TeamsAttachment {
            content_type: "application/vnd.microsoft.card.adaptive".to_owned(),
            content: TeamsCard {
                kind: "AdaptiveCard".to_owned(),
                version: "1.4".to_owned(),
                body: vec![TeamsBlock {
                    kind: "TextBlock".to_owned(),
                    text: text.to_owned(),
                    wrap: true,
                }],
            },
        }],
    }
}

fn card_text(post: &Captured) -> String {
    let card: TeamsMessage = serde_json::from_slice(&post.body).unwrap();
    card.attachments[0].content.body[0].text.clone()
}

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

// the direct probe stamps the server's local time, which the test does not control, so only its shape is fixed
fn assert_direct_probe_card(post: &Captured) {
    assert_eq!(post.path, "/teams-daily");
    assert_eq!(post.content_type.as_deref(), Some("application/json"));
    let probe = card_text(post);
    let stamp = probe
        .strip_prefix("Alert type: `budget_alerts`\nLevel: `Low`\nTimestamp: `")
        .and_then(|rest| rest.strip_suffix("`\n\nMessage: This is a test MS Teams alert message"))
        .unwrap();
    let fields: Vec<&str> = stamp.split(':').collect();
    assert_eq!(fields.len(), 3_usize, "{stamp}");
    assert!(
        fields
            .iter()
            .all(|field| field.len() == 2_usize && field.bytes().all(|byte| byte.is_ascii_digit())),
        "{stamp}"
    );
    let direct_card: TeamsMessage = serde_json::from_slice(&post.body).unwrap();
    assert_eq!(direct_card, teams_card(&probe));
}

// moves the paused Tokio clock, and the epoch with it, until the epoch reads the target
async fn advance_epoch_to(served: &Served, target: f64) {
    let remaining = target.sub(served.clock.read());
    advance(Duration::from_secs_f64(remaining)).await;
}

// no per-type map, so the probe sends the one budget test alert to SLACK_WEBHOOK_URL
#[tokio::test]
async fn the_ordinary_slack_probe_sends_the_budget_test_alert_to_the_default_webhook() {
    let webhook = Webhook::start().await;
    let url = format!("{}/slack-default", webhook.base);
    let served = served(SLACK_ONLY, &[("SLACK_WEBHOOK_URL", url.as_str())]).await;
    let answer = send(&served, Method::GET, "/health/services?service=slack", "").await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert!(answer.text.contains("budget_alerts"), "{}", answer.text);
    flush(&served.state.shared.proxy_logging).await;
    let posts = webhook.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/slack-default");
    assert_eq!(posts[0].content_type.as_deref(), Some("application/json"));
    assert_eq!(
        posts[0].text,
        format!(
            "Alert type: `budget_alerts`\nLevel: `Low`\nTimestamp: `{START_TIMESTAMP}`\n\nMessage: This is a test slack alert message"
        )
    );
    served.shutdown().await;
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
    flush(&served.state.shared.proxy_logging).await;
    let posts = webhook.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/slack-daily");
    assert_eq!(posts[0].content_type.as_deref(), Some("application/json"));
    assert_eq!(posts[0].text, DAILY_TEXT);
    served.shutdown().await;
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
    flush(&served.state.shared.proxy_logging).await;
    assert!(webhook.arrived(1_usize).await);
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
    assert_eq!(posts[0].path, "/teams-daily");
    assert_eq!(posts[0].content_type.as_deref(), Some("application/json"));
    let batched: TeamsMessage = serde_json::from_slice(&posts[0].body).unwrap();
    assert_eq!(batched, teams_card(DAILY_TEXT));
    assert_direct_probe_card(&posts[1]);
    served.shutdown().await;
}

// Tokio's paused clock drives both the one second flush timer and the epoch: Teams leaves on the first round, the round one second before the deadline holds the digest, and the round at it sends the digest once
#[tokio::test(start_paused = true)]
async fn the_periodic_flush_sends_the_slack_digest_once_at_its_deadline() {
    let webhook = Webhook::start().await;
    let teams = format!("{}/teams-daily", webhook.base);
    let served = served(SLACK_AND_TEAMS, &[("MS_TEAMS_WEBHOOK_URL", teams.as_str())]).await;
    let slack = RawWebhookUrl::Single(format!("{}/slack-daily", webhook.base));
    let day_long = r#"{"daily_reports": {"digest": true, "digest_interval": 86400}}"#;
    slack_and_teams(&served, slack, Some(day_long));
    served.set_clock(START, Pace::Elapsing);
    let answer = send(&served, Method::GET, "/health/services?service=slack", "").await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert!(webhook.arrived(1_usize).await);
    advance_epoch_to(&served, BEFORE_DEADLINE).await;
    // less than one flush interval, so the round woken one second before the deadline runs and the next one does not
    sleep(Duration::from_millis(100_u64)).await;
    assert_eq!(webhook.count(), 1_usize);
    advance_epoch_to(&served, PAST_DEADLINE).await;
    assert!(webhook.arrived(2_usize).await);
    assert!(
        served.clock.read() < NEXT_ROUND,
        "a later round sent the digest"
    );
    sleep(FLUSH_ROUNDS).await;
    let posts = webhook.finish(2_usize).await;
    assert_eq!(posts.len(), 2_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/teams-daily");
    assert_eq!(card_text(&posts[0]), DAILY_TEXT);
    assert_eq!(posts[1].path, "/slack-daily");
    assert_eq!(
        posts[1].text,
        format!(
            "Alert type: `daily_reports` (Digest)\nLevel: `Low`\nStart: `2023-11-14 {START_TIMESTAMP}`\nEnd: `2023-11-14 {START_TIMESTAMP}`\nCount: `1`\n\nMessage: Daily Reports test alert"
        )
    );
    served.shutdown().await;
}
