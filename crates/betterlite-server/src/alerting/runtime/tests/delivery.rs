use std::collections::BTreeMap;

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_logging::alert_batching::alert_delivery::WebhookAlertError;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel, SendAlertError};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;

use super::support::{FakeDelivery, Fixture, WEBHOOK_URL, budget_event, capture_logs};
use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::error::{AlertRuntimeError, RuntimeSinkError};

#[derive(serde::Deserialize)]
struct BudgetWebhookBody {
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    spend: Decimal,
    event: String,
    event_message: String,
    event_group: String,
    user_id: Option<String>,
}

fn webhook_runtime(fixture: &Fixture, delivery: FakeDelivery) -> AlertRuntime<FakeDelivery> {
    fixture.with_options(delivery, |options| {
        options.alerting = Some(vec![AlertDestination::Webhook]);
    })
}

fn slack_runtime(fixture: &Fixture) -> AlertRuntime<FakeDelivery> {
    fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting = Some(vec![AlertDestination::Slack]);
        options.alert_types = vec![AlertType::LlmTooSlow];
        options.alert_to_webhook_url = Some(BTreeMap::from([(
            AlertType::LlmTooSlow,
            RawWebhookUrl::Single(WEBHOOK_URL.to_owned()),
        )]));
    })
}

fn budget_alert(metadata: &IndexMap<String, Json>) -> Alert<'_> {
    Alert {
        message: "budget crossed",
        level: AlertLevel::High,
        alert_type: AlertType::BudgetAlerts,
        alerting_metadata: metadata,
        user_info: None,
        request_model: None,
        api_base: None,
        kwargs: metadata,
    }
}

#[tokio::test]
async fn a_budget_webhook_alert_goes_through_the_dispatcher() {
    let fixture = Fixture::new(&[
        ("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600"),
        ("WEBHOOK_URL", WEBHOOK_URL),
    ]);
    let delivery = FakeDelivery::answering(200);
    let runtime = webhook_runtime(&fixture, delivery.clone());
    let event = budget_event();
    let metadata = IndexMap::new();
    let mut alert = budget_alert(&metadata);
    alert.user_info = Some(&event);
    runtime
        .send_alert(alert)
        .await
        .expect("the webhook accepts the budget alert");
    let posts = delivery.posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].url, WEBHOOK_URL);
    let body: BudgetWebhookBody =
        serde_json::from_slice(&posts[0].body).expect("the body is the budget webhook event");
    assert_eq!(body.event, "budget_crossed");
    assert_eq!(body.event_message, "Budget Crossed");
    assert_eq!(body.event_group, "user");
    assert_eq!(body.user_id.as_deref(), Some("user-1"));
    assert_eq!(body.spend, Decimal::from(12_i32));
}

#[tokio::test]
async fn a_budget_webhook_answered_without_sending_is_logged() {
    let (logs, guard) = capture_logs();
    let fixture = Fixture::new(&[
        ("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600"),
        ("WEBHOOK_URL", WEBHOOK_URL),
    ]);
    let delivery = FakeDelivery::answering(202);
    let runtime = webhook_runtime(&fixture, delivery.clone());
    let event = budget_event();
    let metadata = IndexMap::new();
    let mut alert = budget_alert(&metadata);
    alert.user_info = Some(&event);
    runtime
        .send_alert(alert)
        .await
        .expect("a 202 answer is not an error");
    assert_eq!(delivery.post_count(), 1);
    assert!(
        logs.contents()
            .contains("the budget webhook answered without sending")
    );
    drop(guard);
}

#[tokio::test]
async fn a_budget_webhook_without_a_url_is_a_typed_error() {
    let fixture = Fixture::new(&[]);
    let runtime = webhook_runtime(&fixture, FakeDelivery::answering(200));
    let event = budget_event();
    let metadata = IndexMap::new();
    let mut alert = budget_alert(&metadata);
    alert.user_info = Some(&event);
    let result = runtime.send_alert(alert).await;
    assert!(matches!(
        result,
        Err(AlertRuntimeError::Send(SendAlertError::Budget(
            RuntimeSinkError::Webhook(WebhookAlertError::MissingUrl)
        )))
    ));
}

#[tokio::test]
async fn a_slack_alert_is_queued_through_the_dispatcher() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = slack_runtime(&fixture);
    let metadata = IndexMap::new();
    let kwargs = IndexMap::new();
    let alert = Alert {
        message: "the request was slow",
        level: AlertLevel::Medium,
        alert_type: AlertType::LlmTooSlow,
        alerting_metadata: &metadata,
        user_info: None,
        request_model: Some("gpt-4o"),
        api_base: None,
        kwargs: &kwargs,
    };
    runtime
        .send_alert(alert)
        .await
        .expect("the slack alert is queued");
    let pending = runtime.snapshot().delivery.queue.pending();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].payload.text.contains("the request was slow"));
    assert_eq!(pending[0].url.expose_secret(), WEBHOOK_URL);
}

#[tokio::test]
async fn a_slack_alert_without_a_webhook_is_a_typed_error() {
    let fixture = Fixture::new(&[]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting = Some(vec![AlertDestination::Slack]);
        options.alert_types = vec![AlertType::LlmTooSlow];
    });
    let metadata = IndexMap::new();
    let kwargs = IndexMap::new();
    let alert = Alert {
        message: "the request was slow",
        level: AlertLevel::Medium,
        alert_type: AlertType::LlmTooSlow,
        alerting_metadata: &metadata,
        user_info: None,
        request_model: None,
        api_base: None,
        kwargs: &kwargs,
    };
    let result = runtime.send_alert(alert).await;
    assert!(matches!(
        result,
        Err(AlertRuntimeError::Send(SendAlertError::MissingWebhookUrl(
            _
        )))
    ));
}
