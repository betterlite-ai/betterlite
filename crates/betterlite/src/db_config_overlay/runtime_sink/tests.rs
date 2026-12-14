#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::alert_settings::types::{
    AlertType, AlertTypeConfig, DEFAULT_ALERT_TYPES, DEFAULT_DAILY_REPORT_FREQUENCY,
};
use betterlite_config::sections::alert_settings::webhooks::WebhookUrl;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_logging::testing::proxy_logging;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;

use super::{DatabaseConfigRows, LiveRuntimeSink, ProxyLoggingAlerts};
use crate::config_boot::alerting::load_alerting_settings;
use crate::config_boot::test_support::capture_logs;
use crate::db_config_overlay::state::{ConfigRowReader as _, RuntimeEffect, RuntimeSink as _};

const INSERT_CONFIG_SQL: &str =
    r#"INSERT INTO "LiteLLM_Config" ("param_name", "param_value") VALUES ($1, $2::text::jsonb)"#;
const SEEDED_NAME: &str = "general_settings";
const SEEDED_VALUE: &str = r#"{"master_key": "sk-db"}"#;
const RICH_NAME: &str = "litellm_settings";
const RICH_VALUE: &str = r#"{"nothing": null, "enabled": true, "ratio": 1.5, "label": "text", "items": [false, 2, null, {"deep": ["x"]}], "empty": {}}"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn test_url() -> Option<SecretString> {
    Environment::parse_from(["runtime-sink-tests"])
        .url
        .map(SecretString::from)
}

struct Case {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
}

impl Case {
    async fn new() -> Self {
        let fixture = PostgresFixture::provision_with_statements(
            test_url().as_ref(),
            catalog_statements(&PACKAGED_CATALOGS).unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let manager = Manager::new(config, NoTls);
        let pool = Pool::builder(manager).max_size(2).build().unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

fn parse(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn live_sink() -> (LiveRuntimeSink, Arc<ProxyLogging>, Arc<RuntimeOverrides>) {
    let logging = proxy_logging().unwrap().logging;
    let overrides = Arc::new(RuntimeOverrides::default());
    let sink = LiveRuntimeSink {
        logging: Arc::clone(&logging),
        overrides: Arc::clone(&overrides),
    };
    (sink, logging, overrides)
}

#[test]
fn an_alerting_effect_reaches_proxy_logging() {
    let (sink, logging, _) = live_sink();
    let names = vec![
        JsonValue::String("slack".to_owned()),
        JsonValue::String("email".to_owned()),
        JsonValue::String("ms_teams".to_owned()),
        JsonValue::String("sentry".to_owned()),
        JsonValue::String("webhook".to_owned()),
        JsonValue::String("pagerduty".to_owned()),
    ];
    sink.apply(RuntimeEffect::Alerting(names));
    assert_eq!(
        logging.alerting(),
        Some(vec![
            AlertDestination::Slack,
            AlertDestination::Email,
            AlertDestination::MsTeams,
            AlertDestination::Sentry,
            AlertDestination::Webhook,
        ])
    );
}

#[test]
fn an_alert_types_effect_keeps_the_alerting_list() {
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::String(
        "slack".to_owned(),
    )]));
    sink.apply(RuntimeEffect::AlertTypes(parse(r#"["budget_alerts"]"#)));
    assert_eq!(logging.alerting(), Some(vec![AlertDestination::Slack]));
    assert_eq!(logging.alert_types(), vec![AlertType::BudgetAlerts]);
}

#[test]
fn an_alerting_args_effect_updates_the_alerting_args() {
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::String(
        "slack".to_owned(),
    )]));
    sink.apply(RuntimeEffect::AlertingArgs(parse(
        r#"{"daily_report_frequency": 60}"#,
    )));
    assert_eq!(logging.alerting_args().daily_report_frequency, 60);
    assert_eq!(logging.alerting(), Some(vec![AlertDestination::Slack]));
    let snapshot = logging.slack_alerting().snapshot();
    assert_eq!(
        snapshot.settings.alerting_threshold_seconds.to_bits(),
        300.0_f64.to_bits()
    );
}

#[test]
fn an_alert_to_webhook_url_effect_updates_the_webhook_map() {
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::AlertToWebhookUrl(parse(
        r#"{"budget_alerts": "https://example.test/hook"}"#,
    )));
    let snapshot = logging.slack_alerting().snapshot();
    let Some(webhooks) = snapshot.settings.alert_to_webhook_url else {
        panic!("the webhook map was stored");
    };
    let Some(WebhookUrl::Single(url)) = webhooks.get(&AlertType::BudgetAlerts) else {
        panic!("the budget webhook is a single URL");
    };
    assert_eq!(url.expose_secret(), "https://example.test/hook");
}

#[test]
fn invalid_alerting_effects_are_logged_and_change_nothing() {
    let (logs, _guard) = capture_logs();
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::Bool(true)]));
    sink.apply(RuntimeEffect::AlertTypes(parse(r#""budget_alerts""#)));
    assert_eq!(logging.alerting(), None);
    assert_eq!(logging.alert_types(), DEFAULT_ALERT_TYPES.to_vec());
    let text = logs.contents();
    assert!(text.contains("the alerting setting could not be read"));
    assert!(text.contains("the alert_types setting could not be read"));
}

#[test]
fn a_null_alerting_field_changes_nothing() {
    let (logs, _guard) = capture_logs();
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::AlertTypes(JsonValue::Null));
    sink.apply(RuntimeEffect::AlertingArgs(JsonValue::Null));
    sink.apply(RuntimeEffect::AlertToWebhookUrl(JsonValue::Null));
    assert_eq!(logging.alerting(), None);
    assert_eq!(logging.alert_types(), DEFAULT_ALERT_TYPES.to_vec());
    assert_eq!(
        logging.alerting_args().daily_report_frequency,
        DEFAULT_DAILY_REPORT_FREQUENCY
    );
    let text = logs.contents();
    assert!(!text.contains("could not be read"));
    assert!(!text.contains("could not be applied"));
}

#[test]
fn a_failing_alerting_args_effect_is_logged_and_changes_nothing() {
    let (logs, _guard) = capture_logs();
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::AlertingArgs(parse(
        r#"{"daily_report_frequency": -1}"#,
    )));
    assert_eq!(
        logging.alerting_args().daily_report_frequency,
        DEFAULT_DAILY_REPORT_FREQUENCY
    );
    assert!(
        logs.contents()
            .contains("the alerting settings could not be applied")
    );
}

#[test]
fn a_litellm_setting_effect_is_readable_from_runtime_overrides() {
    let (sink, _, overrides) = live_sink();
    let value = parse(r#"{"max_tokens": 12}"#);
    sink.apply(RuntimeEffect::LitellmSetting {
        key: "default_internal_user_params",
        value: value.clone(),
    });
    assert_eq!(overrides.get("default_internal_user_params"), Some(value));
    assert_eq!(overrides.get("budget_rollover"), None);
}

#[test]
fn url_effects_are_stored_apart_in_runtime_overrides() {
    let (sink, _, overrides) = live_sink();
    let user = parse(r#"["user.example"]"#);
    let provider = parse(r#"["provider.example"]"#);
    sink.apply(RuntimeEffect::UserUrlAllowedHosts(user.clone()));
    sink.apply(RuntimeEffect::UserUrlValidation(false));
    sink.apply(RuntimeEffect::ProviderUrlAllowedHosts(provider.clone()));
    assert_eq!(overrides.user_url_allowed_hosts(), Some(user));
    assert_eq!(overrides.user_url_validation(), Some(false));
    assert_eq!(overrides.provider_url_allowed_hosts(), Some(provider));
}

#[test]
fn an_alerting_block_through_proxy_logging_alerts_reaches_proxy_logging() {
    let logging = proxy_logging().unwrap().logging;
    let alerts = ProxyLoggingAlerts {
        logging: Arc::clone(&logging),
    };
    let settings = parse(
        r#"{"alerting":["slack"],"alerting_threshold":30,"alert_types":["budget_alerts"],"alerting_args":{"daily_report_frequency":60},"alert_to_webhook_url":{"budget_alerts":"https://example.test/hook"},"alert_type_config":{"budget_alerts":{"digest":true,"digest_interval":120}}}"#,
    );
    load_alerting_settings(&settings, &alerts).unwrap();
    assert_eq!(logging.alerting(), Some(vec![AlertDestination::Slack]));
    assert_eq!(logging.alert_types(), vec![AlertType::BudgetAlerts]);
    assert_eq!(logging.alerting_args().daily_report_frequency, 60);
    let snapshot = logging.slack_alerting().snapshot();
    assert_eq!(
        snapshot.settings.alerting_threshold_seconds.to_bits(),
        30.0_f64.to_bits()
    );
    assert!(
        snapshot
            .settings
            .alert_to_webhook_url
            .as_ref()
            .is_some_and(|webhooks| webhooks.contains_key(&AlertType::BudgetAlerts))
    );
    assert_eq!(
        snapshot
            .settings
            .alert_type_config
            .get(&AlertType::BudgetAlerts),
        Some(&AlertTypeConfig {
            digest: true,
            digest_interval: 120,
        })
    );
}

#[test]
fn an_alerting_port_update_failure_names_the_step() {
    let logging = proxy_logging().unwrap().logging;
    let alerts = ProxyLoggingAlerts {
        logging: Arc::clone(&logging),
    };
    let settings = parse(r#"{"alerting": ["slack"], "alert_types": "budget_alerts"}"#);
    let error = load_alerting_settings(&settings, &alerts).unwrap_err();
    assert_eq!(error.to_string(), "updating the alerting settings failed");
    assert_eq!(logging.alerting(), None);
}

#[test]
fn a_custom_alerting_logger_is_refused_and_boot_continues() {
    let (logs, _guard) = capture_logs();
    let logging = proxy_logging().unwrap().logging;
    let alerts = ProxyLoggingAlerts {
        logging: Arc::clone(&logging),
    };
    let settings = parse(r#"{"alerting": ["slack", "pagerduty"]}"#);
    load_alerting_settings(&settings, &alerts).unwrap();
    assert_eq!(logging.alerting(), Some(vec![AlertDestination::Slack]));
    assert!(logs.contents().contains(
        "[Non-Blocking Error] Error initializing custom logger: initializing a custom alerting logger failed"
    ));
}

#[tokio::test]
async fn the_row_reader_answers_a_seeded_row_and_none_for_a_missing_one() {
    let case = Case::new().await;
    let session = case.store.session().await.unwrap();
    let values: &[&(dyn ToSql + Sync)] = &[&SEEDED_NAME, &SEEDED_VALUE];
    session.execute(INSERT_CONFIG_SQL, values).await.unwrap();
    let rich_values: &[&(dyn ToSql + Sync)] = &[&RICH_NAME, &RICH_VALUE];
    session
        .execute(INSERT_CONFIG_SQL, rich_values)
        .await
        .unwrap();
    drop(session);
    let reader = DatabaseConfigRows {
        store: Arc::clone(&case.store),
    };
    assert_eq!(
        reader.config_param(SEEDED_NAME).await.unwrap(),
        Some(parse(SEEDED_VALUE))
    );
    assert_eq!(
        reader.config_param(RICH_NAME).await.unwrap(),
        Some(parse(RICH_VALUE))
    );
    assert_eq!(reader.config_param("router_settings").await.unwrap(), None);
    drop(reader);
    case.close().await;
}

#[tokio::test]
async fn the_row_reader_reports_no_database_connection() {
    let reader = DatabaseConfigRows {
        store: Arc::new(PostgresStore { pool: None }),
    };
    let error = reader.config_param("general_settings").await.unwrap_err();
    assert!(matches!(error, DbError::NoDbConnected));
}
