use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::alert_settings::types::{AlertType, AlertTypeConfig};
use betterlite_config::sections::alert_settings::webhooks::WebhookUrl;
use betterlite_logging::alert_digest::DigestAlert;
use secrecy::SecretString;

use super::support::{
    FakeDelivery, Fixture, WEBHOOK_URL, args, capture_logs, queue_item, run_flush_interval,
    update_from,
};

#[tokio::test]
async fn empty_destinations_and_args_admit_one_live_timer() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = fixture.runtime(FakeDelivery::answering(200));
    runtime
        .update_values(update_from(r#"{"alerting": []}"#))
        .expect("empty destinations update");
    assert_eq!(fixture.tasks.len(), 1);
    runtime
        .update_values(update_from(r#"{"alerting_args": {}}"#))
        .expect("empty args update");
    assert_eq!(fixture.tasks.len(), 1);
}

#[tokio::test]
async fn updates_without_destinations_or_args_admit_no_timer() {
    let fixture = Fixture::new(&[]);
    let runtime = fixture.runtime(FakeDelivery::answering(200));
    runtime
        .update_values(update_from(
            r#"{"alerting_threshold_seconds": 5.0, "alert_types": ["llm_too_slow"], "alert_type_config": {"budget_alerts": {"digest": true}}, "alert_to_webhook_url": {"llm_exceptions": "http://webhook.test/alert"}}"#,
        ))
        .expect("the other fields update");
    assert_eq!(fixture.tasks.len(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_finished_flush_timer_is_restarted() {
    let fixture = Fixture::new(&[]);
    let delivery = FakeDelivery::answering(200);
    delivery.panic_on_next_post();
    let runtime = fixture.runtime(delivery.clone());
    runtime
        .update_values(update_from(r#"{"alerting": []}"#))
        .expect("empty destinations update");
    let _enqueued = runtime
        .snapshot()
        .delivery
        .queue
        .enqueue(queue_item("a queued alert"));
    run_flush_interval(&delivery, 1).await;
    assert_eq!(delivery.post_count(), 1);
    runtime
        .update_values(update_from(r#"{"alerting_args": {}}"#))
        .expect("empty args update");
    run_flush_interval(&delivery, 2).await;
    assert_eq!(delivery.post_count(), 2);
}

#[tokio::test]
async fn queued_alerts_and_digests_survive_updates() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = fixture.runtime(FakeDelivery::answering(200));
    let before = runtime.snapshot();
    let _enqueued = before.delivery.queue.enqueue(queue_item("a queued alert"));
    before.delivery.digests.record(DigestAlert {
        alert_type: AlertType::LlmExceptions,
        request_model: None,
        api_base: None,
        message: "a digest message",
        level: "Low",
        webhook_url: WebhookUrl::Single(SecretString::from(WEBHOOK_URL)),
    });
    runtime
        .update_values(update_from(
            r#"{"alerting": [], "alerting_threshold_seconds": 5.0}"#,
        ))
        .expect("the update keeps the handles");
    let snapshot = runtime.snapshot();
    assert!(Arc::ptr_eq(&before.delivery, &snapshot.delivery));
    assert!(Arc::ptr_eq(&before.cache, &snapshot.cache));
    assert!(Arc::ptr_eq(&before.hanging_check, &snapshot.hanging_check));
    let pending = snapshot.delivery.queue.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].payload.text, "a queued alert");
    let digests = snapshot.delivery.digests.state.lock().unwrap();
    assert_eq!(digests.entries.len(), 1);
}

#[tokio::test]
async fn a_digest_flushes_once_its_interval_elapses() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alert_type_config = BTreeMap::from([(
            AlertType::LlmExceptions,
            AlertTypeConfig {
                digest: true,
                digest_interval: 5,
            },
        )]);
    });
    runtime.snapshot().delivery.digests.record(DigestAlert {
        alert_type: AlertType::LlmExceptions,
        request_model: None,
        api_base: None,
        message: "a digest message",
        level: "Low",
        webhook_url: WebhookUrl::Single(SecretString::from(WEBHOOK_URL)),
    });
    fixture.clock.advance(6.0);
    runtime.snapshot().delivery.flush_digest_buckets();
    assert_eq!(runtime.snapshot().delivery.queue.pending().len(), 1);
}

#[tokio::test]
async fn an_updated_console_setting_reaches_the_next_batch() {
    let (logs, guard) = capture_logs();
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = fixture.runtime(FakeDelivery::answering(200));
    runtime
        .update_values(update_from(
            r#"{"alerting_args": {"log_to_console": true}}"#,
        ))
        .expect("the console setting updates");
    let _enqueued = runtime
        .snapshot()
        .delivery
        .queue
        .enqueue(queue_item("a console alert"));
    let report = runtime.snapshot().delivery.async_send_batch().await;
    assert_eq!(report.delivered, 1);
    let contents = logs.contents();
    assert!(contents.contains("alert payload"));
    assert!(contents.contains("a console alert"));
    drop(guard);
}

#[tokio::test]
async fn an_updated_console_setting_stops_the_next_batch_warning() {
    let (logs, guard) = capture_logs();
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting_args = args(86_400, true);
    });
    let _enqueued = runtime
        .snapshot()
        .delivery
        .queue
        .enqueue(queue_item("first console alert"));
    let first = runtime.snapshot().delivery.async_send_batch().await;
    assert_eq!(first.delivered, 1);
    assert!(logs.contents().contains("first console alert"));
    runtime
        .update_values(update_from(
            r#"{"alerting_args": {"log_to_console": false}}"#,
        ))
        .expect("the console setting updates");
    let _second_enqueued = runtime
        .snapshot()
        .delivery
        .queue
        .enqueue(queue_item("second console alert"));
    let second = runtime.snapshot().delivery.async_send_batch().await;
    assert_eq!(second.delivered, 1);
    assert!(!logs.contents().contains("second console alert"));
    drop(guard);
}
