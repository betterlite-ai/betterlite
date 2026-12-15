#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use super::support::{Harness, dual_cache, json, sealed};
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

#[tokio::test]
async fn recovered_override_transport_failure_does_not_alert() {
    let harness = Harness::start(None).await;
    let database = harness.database();
    let config = format!(
        r#"{{"vault_addr":"https://vault.test","vault_token":"{}"}}"#,
        sealed(harness.cipher.as_ref(), "retry-token")
    );
    database.seed_override("hashicorp_vault", &config).await;
    let session = database.handle.store.session().await.unwrap();
    session
        .batch_execute(FAIL_FIRST_OVERRIDE_READ)
        .await
        .unwrap();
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
    sink.apply(RuntimeEffect::AlertTypes(json(r#"["db_exceptions"]"#)));
    reloads.reload_vault_config().await;
    assert!(alerts.snapshot().delivery.queue.pending().is_empty());
    let attempts = session
        .query_one("SELECT last_value FROM read_attempts", &[])
        .await
        .unwrap();
    assert_eq!(attempts.try_get::<_, i64>(0).unwrap(), 2);
    let live = harness.environment.lock().await;
    assert_eq!(
        live.get("HCP_VAULT_TOKEN").map(String::as_str),
        Some("retry-token")
    );
    drop(live);
    drop(session);
    harness.close().await;
}

const FAIL_FIRST_OVERRIDE_READ: &str = r#"
CREATE SEQUENCE read_attempts;
CREATE FUNCTION read_override(value jsonb) RETURNS jsonb AS $$
BEGIN
    IF nextval('read_attempts') = 1 THEN
        RAISE EXCEPTION 'transient database connection failure' USING ERRCODE = '08006';
    END IF;
    RETURN value;
END;
$$ LANGUAGE plpgsql;
ALTER TABLE "LiteLLM_ConfigOverrides" RENAME TO original_overrides;
CREATE VIEW "LiteLLM_ConfigOverrides" AS
    SELECT config_type, read_override(config_value) AS config_value FROM original_overrides;
"#;
