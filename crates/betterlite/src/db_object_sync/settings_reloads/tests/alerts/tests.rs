#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use super::support::{Harness, dual_cache, json};
use crate::db_config_overlay::runtime_sink::LiveRuntimeSink;
use crate::db_config_overlay::state::{RuntimeEffect, RuntimeSink as _};

#[tokio::test]
async fn failed_beta_header_read_alerts_the_proxy() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let sink = LiveRuntimeSink {
        logging: Arc::clone(&harness.logging),
        overrides: Arc::new(RuntimeOverrides::default()),
    };
    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::String(
        "slack".to_owned(),
    )]));
    sink.apply(RuntimeEffect::AlertToWebhookUrl(json(
        r#"{"db_exceptions":"https://example.test/hook"}"#,
    )));
    let alerts = harness.logging.slack_alerting();
    sink.apply(RuntimeEffect::AlertTypes(json(r#"["budget_alerts"]"#)));
    reloads.reload_beta_headers().await;
    assert!(alerts.snapshot().delivery.queue.pending().is_empty());

    sink.apply(RuntimeEffect::AlertTypes(json(r#"["db_exceptions"]"#)));
    reloads.reload_beta_headers().await;
    let pending = alerts.snapshot().delivery.queue.pending();
    assert_eq!(pending.len(), 1);
    assert!(
        pending[0]
            .payload
            .text
            .contains("DB read/write call failed")
    );

    sink.apply(RuntimeEffect::AlertTypes(json(r#"["budget_alerts"]"#)));
    reloads.reload_beta_headers().await;
    assert_eq!(alerts.snapshot().delivery.queue.pending().len(), 1);
}
