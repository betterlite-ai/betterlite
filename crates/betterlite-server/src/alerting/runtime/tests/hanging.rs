use std::collections::BTreeMap;

use betterlite_cache::dual_cache::CacheOptions;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::support::{FakeDelivery, Fixture, WEBHOOK_URL, hanging_request, update_from};
use crate::alerting::runtime::AlertRuntime;
use crate::routes::tests::snapshot_over;

fn hanging_runtime(fixture: &Fixture, threshold_seconds: f64) -> AlertRuntime<FakeDelivery> {
    fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting_threshold_seconds = threshold_seconds;
        options.alerting = Some(vec![AlertDestination::Slack]);
        options.alert_types = vec![AlertType::LlmRequestsHanging];
        options.alert_to_webhook_url = Some(BTreeMap::from([(
            AlertType::LlmRequestsHanging,
            RawWebhookUrl::Single(WEBHOOK_URL.to_owned()),
        )]));
    })
}

fn pending_alerts(runtime: &AlertRuntime<FakeDelivery>) -> usize {
    runtime.snapshot().delivery.queue.pending().len()
}

#[tokio::test]
async fn the_hanging_cache_keeps_requests_across_a_threshold_update() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = hanging_runtime(&fixture, 10.0);
    let request = hanging_request("request-1");
    runtime
        .snapshot()
        .hanging_check
        .add_hanging_request(Some(&request))
        .await
        .expect("the request enters the hanging cache");
    fixture.clock.advance(20.0);
    runtime
        .update_values(update_from(r#"{"alerting_threshold_seconds": 1.0}"#))
        .expect("the threshold update");
    runtime.snapshot().hanging_check.send_hanging_alerts().await;
    assert_eq!(pending_alerts(&runtime), 1);
}

#[tokio::test]
async fn the_hanging_cache_expires_with_the_construction_threshold() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = hanging_runtime(&fixture, 10.0);
    runtime
        .update_values(update_from(r#"{"alerting_threshold_seconds": 1.0}"#))
        .expect("the threshold update");
    let request = hanging_request("request-2");
    runtime
        .snapshot()
        .hanging_check
        .add_hanging_request(Some(&request))
        .await
        .expect("the request enters the hanging cache");
    fixture.clock.advance(70.0);
    runtime.snapshot().hanging_check.send_hanging_alerts().await;
    assert_eq!(pending_alerts(&runtime), 1);
}

#[tokio::test]
async fn a_request_below_the_threshold_does_not_alert() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = hanging_runtime(&fixture, 10.0);
    let request = hanging_request("request-3");
    runtime
        .snapshot()
        .hanging_check
        .add_hanging_request(Some(&request))
        .await
        .expect("the request enters the hanging cache");
    fixture.clock.advance(5.0);
    runtime.snapshot().hanging_check.send_hanging_alerts().await;
    assert_eq!(pending_alerts(&runtime), 0);
}

#[tokio::test]
async fn a_completed_request_is_dropped_without_an_alert() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = hanging_runtime(&fixture, 10.0);
    let request = hanging_request("request-4");
    runtime
        .snapshot()
        .hanging_check
        .add_hanging_request(Some(&request))
        .await
        .expect("the request enters the hanging cache");
    runtime
        .snapshot()
        .cache
        .async_set_cache(
            "request_status:request-4",
            &Json::Bool(true),
            CacheOptions::default(),
        )
        .await;
    fixture.clock.advance(20.0);
    runtime.snapshot().hanging_check.send_hanging_alerts().await;
    assert_eq!(pending_alerts(&runtime), 0);
}

fn deployed_request(request_id: &str, model: &str) -> IndexMap<String, Json> {
    let mut request = hanging_request(request_id);
    request.insert("model".to_owned(), Json::Text(model.to_owned()));
    request.insert("deployment".to_owned(), Json::Object(IndexMap::new()));
    request
}

async fn alerted_text(runtime: &AlertRuntime<FakeDelivery>, fixture: &Fixture, id: &str) -> String {
    let request = deployed_request(id, "swapped-in-model");
    let check = runtime.snapshot().hanging_check;
    check
        .add_hanging_request(Some(&request))
        .await
        .expect("the request enters the hanging cache");
    fixture.clock.advance(20.0);
    check.send_hanging_alerts().await;
    let pending = runtime.snapshot().delivery.queue.pending();
    pending
        .last()
        .expect("the hanging alert")
        .payload
        .text
        .clone()
}

#[tokio::test]
async fn hanging_api_base_follows_a_swapped_cost_map() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = hanging_runtime(&fixture, 10.0);
    let before = alerted_text(&runtime, &fixture, "request-5").await;
    assert!(before.contains("API Base: ``"), "{before}");
    fixture.model_cost.store(snapshot_over(
        r#"{"swapped-in-model": {"litellm_provider": "openai", "mode": "chat"}}"#,
    ));
    let after = alerted_text(&runtime, &fixture, "request-6").await;
    assert!(
        after.contains("API Base: `https://api.openai.com`"),
        "{after}"
    );
}
