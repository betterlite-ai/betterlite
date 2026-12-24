#![cfg(test)]

mod redaction;
mod row_errors;

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use betterlite_config::sections::alert_settings::types::{
    AlertType, AlertTypeConfig, DEFAULT_ALERT_TYPES, DEFAULT_DAILY_REPORT_FREQUENCY,
};
use betterlite_config::sections::alert_settings::webhooks::WebhookUrl;
use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::{
    FailureFuture, FailureSink, OperationCallType, TableFailureEvent, TableOpsError,
};
use betterlite_db::tool_spend::RetryPause;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redact::secret::MINIMUM_CUSTOM_KEY_LENGTH;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_logging::testing::proxy_logging;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool, PoolError, Runtime};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;

use super::redaction::AlertRedactor;
use super::{
    DatabaseConfigRows, LiveRuntimeSink, ProxyLoggingAlerts, ProxyLoggingFailureSink,
    is_row_transport_failure,
};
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
    async fn with_pool(max_size: usize, wait_timeout: Option<Duration>) -> Self {
        let fixture = PostgresFixture::provision_with_statements(
            test_url().as_ref(),
            catalog_statements(&PACKAGED_CATALOGS).unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let manager = Manager::new(config, NoTls);
        let mut builder = Pool::builder(manager)
            .max_size(max_size)
            .runtime(Runtime::Tokio1);
        if let Some(delay) = wait_timeout {
            builder = builder.wait_timeout(Some(delay));
        }
        let pool = builder.build().unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    async fn new() -> Self {
        Self::with_pool(2, None).await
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

fn default_redactor() -> Arc<AlertRedactor> {
    Arc::new(AlertRedactor::new(MINIMUM_CUSTOM_KEY_LENGTH))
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

fn configure_database_alerts(sink: &LiveRuntimeSink) {
    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::String(
        "slack".to_owned(),
    )]));
    sink.apply(RuntimeEffect::AlertTypes(parse(r#"["db_exceptions"]"#)));
    sink.apply(RuntimeEffect::AlertToWebhookUrl(parse(
        r#"{"db_exceptions":"https://example.test/hook"}"#,
    )));
}

fn pending_alert_messages(logging: &ProxyLogging) -> Vec<String> {
    logging
        .slack_alerting()
        .snapshot()
        .delivery
        .queue
        .pending()
        .into_iter()
        .map(|item| item.payload.text)
        .collect()
}

struct StepClock {
    base: Instant,
    step: Duration,
    calls: Mutex<u32>,
}

impl StepClock {
    fn new(step: Duration) -> Self {
        Self {
            base: Instant::now(),
            step,
            calls: Mutex::new(0),
        }
    }
}

impl WriteClock for StepClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn instant(&self) -> Instant {
        let mut guard = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        let current = *guard;
        *guard = current.saturating_add(1_u32);
        drop(guard);
        let offset = self.step.saturating_mul(current);
        self.base.checked_add(offset).unwrap_or(self.base)
    }
}

#[derive(Default)]
struct RecordingPause {
    delays: Mutex<Vec<Duration>>,
}

impl RetryPause for RecordingPause {
    fn pause(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.delays
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(delay);
        Box::pin(async {})
    }
}

struct NoFailures;

impl FailureSink<Infallible> for NoFailures {
    fn record(&self, _event: TableFailureEvent<'_, Infallible>) -> FailureFuture<'_> {
        Box::pin(async {})
    }
}

fn row_reader(
    store: Arc<PostgresStore>,
    step: Duration,
    failures: Arc<dyn FailureSink<Infallible>>,
) -> DatabaseConfigRows {
    let clock: Arc<dyn WriteClock> = Arc::new(StepClock::new(step));
    let pause: Arc<dyn RetryPause> = Arc::new(RecordingPause::default());
    DatabaseConfigRows {
        stores: RoutedStores::writer_only(store),
        clock,
        pause,
        failures,
    }
}

#[tokio::test]
async fn an_alerting_effect_reaches_proxy_logging() {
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

#[tokio::test]
async fn unsupported_alerting_destinations_are_reported_without_dropping_supported_ones() {
    let (logs, _guard) = capture_logs();
    let (sink, logging, _) = live_sink();
    let names = vec![
        JsonValue::String("email".to_owned()),
        JsonValue::String("pagerduty".to_owned()),
        JsonValue::String("slack".to_owned()),
    ];
    sink.apply(RuntimeEffect::Alerting(names));
    assert_eq!(
        logging.alerting(),
        Some(vec![AlertDestination::Email, AlertDestination::Slack])
    );
    let text = logs.contents();
    assert!(text.contains("[Non-Blocking Error] alerting destination 2 is not supported"));
    assert!(!text.contains("pagerduty"));
}

#[tokio::test]
async fn an_unsupported_only_alerting_effect_clears_destinations_and_reports_the_position() {
    let (logs, _guard) = capture_logs();
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::String(
        "slack".to_owned(),
    )]));
    assert_eq!(logging.alerting(), Some(vec![AlertDestination::Slack]));
    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::String(
        "pagerduty".to_owned(),
    )]));
    assert_eq!(logging.alerting(), Some(Vec::new()));
    let text = logs.contents();
    assert!(text.contains("[Non-Blocking Error] alerting destination 1 is not supported"));
    assert!(!text.contains("pagerduty"));
}

#[tokio::test]
async fn an_alert_types_effect_keeps_the_alerting_list() {
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::String(
        "slack".to_owned(),
    )]));
    sink.apply(RuntimeEffect::AlertTypes(parse(r#"["budget_alerts"]"#)));
    assert_eq!(logging.alerting(), Some(vec![AlertDestination::Slack]));
    assert_eq!(logging.alert_types(), vec![AlertType::BudgetAlerts]);
}

#[tokio::test]
async fn an_alerting_args_effect_updates_the_alerting_args() {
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

#[tokio::test]
async fn spend_thresholds_use_exact_decimal_text_above_i64_max() {
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::String(
        "slack".to_owned(),
    )]));
    sink.apply(RuntimeEffect::AlertingArgs(parse(
        r#"{"daily_spend_per_user_threshold":9223372036854775809,"monthly_spend_per_user_threshold":92233720368547758070,"spend_anomaly_multiplier":9223372036854775809,"spend_anomaly_min_spend":1234567890123456789012345678}"#,
    )));
    let args = logging.alerting_args();
    assert_eq!(
        args.daily_user_spend_threshold,
        Some("9223372036854775809".parse::<Decimal>().unwrap())
    );
    assert_eq!(
        args.monthly_user_spend_threshold,
        Some("92233720368547758070".parse::<Decimal>().unwrap())
    );
    assert_eq!(
        args.spend_anomaly_multiplier,
        "9223372036854775809".parse::<Decimal>().unwrap()
    );
    assert_eq!(
        args.spend_anomaly_min_spend,
        "1234567890123456789012345678".parse::<Decimal>().unwrap()
    );
}

#[tokio::test]
async fn an_alert_to_webhook_url_effect_updates_the_webhook_map() {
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

#[tokio::test]
async fn invalid_alerting_effects_are_logged_and_change_nothing() {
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

#[tokio::test]
async fn a_null_alerting_field_changes_nothing() {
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

#[tokio::test]
async fn a_failing_alerting_args_effect_is_logged_and_changes_nothing() {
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

#[tokio::test]
async fn a_numeric_log_to_console_alerting_argument_is_rejected() {
    let (logs, _guard) = capture_logs();
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::AlertingArgs(parse(
        r#"{"log_to_console": true}"#,
    )));
    assert!(logging.alerting_args().log_to_console);
    sink.apply(RuntimeEffect::AlertingArgs(parse(
        r#"{"log_to_console": 1}"#,
    )));
    assert!(logging.alerting_args().log_to_console);
    let text = logs.contents();
    assert!(text.contains("the alerting_args setting could not be read"));
    assert!(!text.contains("the alerting settings could not be applied"));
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
fn url_effects_are_stored_as_typed_policies_in_runtime_overrides() {
    let (sink, _, overrides) = live_sink();
    sink.apply(RuntimeEffect::UserUrlAllowedHosts(parse(
        r#"["user.example"]"#,
    )));
    sink.apply(RuntimeEffect::UserUrlValidation(false));
    sink.apply(RuntimeEffect::ProviderUrlAllowedHosts(parse(
        r#"["API.Provider.COM"]"#,
    )));
    assert_eq!(
        overrides.user_url_allowed_hosts(),
        Some(vec!["user.example".to_owned()])
    );
    assert_eq!(overrides.user_url_validation(), Some(false));
    let policy = overrides.url_policy().unwrap();
    assert!(!policy.user_url_validation);
    assert_eq!(
        policy.user_url_allowed_hosts,
        vec!["user.example".to_owned()]
    );
    let provider = overrides.provider_url_policy().unwrap();
    assert_eq!(
        provider.allowed_hosts,
        vec![AllowedDestination {
            host: "api.provider.com".to_owned(),
            scheme: None,
            port: None,
        }]
    );
}

#[test]
fn invalid_url_host_effects_are_logged_and_keep_the_previous_policy() {
    let (logs, _guard) = capture_logs();
    let (sink, _, overrides) = live_sink();
    sink.apply(RuntimeEffect::UserUrlAllowedHosts(parse(
        r#"["allowed.example"]"#,
    )));
    sink.apply(RuntimeEffect::UserUrlValidation(false));
    sink.apply(RuntimeEffect::ProviderUrlAllowedHosts(parse(
        r#"["provider.example"]"#,
    )));
    sink.apply(RuntimeEffect::UserUrlAllowedHosts(JsonValue::String(
        "not-a-list".to_owned(),
    )));
    sink.apply(RuntimeEffect::ProviderUrlAllowedHosts(parse(
        r#"{"hosts": ["ignored.example"]}"#,
    )));
    assert_eq!(
        overrides.user_url_allowed_hosts(),
        Some(vec!["allowed.example".to_owned()])
    );
    let user_policy = overrides.url_policy().unwrap();
    assert!(!user_policy.user_url_validation);
    assert_eq!(
        user_policy.user_url_allowed_hosts,
        vec!["allowed.example".to_owned()]
    );
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(vec![AllowedDestination {
            host: "provider.example".to_owned(),
            scheme: None,
            port: None,
        }])
    );
    let text = logs.contents();
    assert!(text.contains("the user_url_allowed_hosts setting must be a list of host strings"));
    assert!(text.contains("the provider_url_allowed_hosts setting must be a list of host strings"));
}

#[tokio::test]
async fn an_alerting_block_through_proxy_logging_alerts_reaches_proxy_logging() {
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

#[tokio::test]
async fn a_custom_alerting_logger_is_refused_and_boot_continues() {
    let (logs, _guard) = capture_logs();
    let logging = proxy_logging().unwrap().logging;
    let alerts = ProxyLoggingAlerts {
        logging: Arc::clone(&logging),
    };
    let settings = parse(r#"{"alerting": ["slack", "pagerduty"]}"#);
    load_alerting_settings(&settings, &alerts).unwrap();
    assert_eq!(logging.alerting(), Some(vec![AlertDestination::Slack]));
    let text = logs.contents();
    assert!(text.contains(
        "[Non-Blocking Error] Error initializing custom logger: initializing a custom alerting logger failed"
    ));
    assert!(text.contains("[Non-Blocking Error] alerting destination 2 is not supported"));
    assert!(!text.contains("pagerduty"));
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
    let reader = row_reader(
        Arc::clone(&case.store),
        Duration::from_millis(10),
        Arc::new(NoFailures),
    );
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
    let reader = row_reader(
        Arc::new(PostgresStore { pool: None }),
        Duration::from_millis(10),
        Arc::new(NoFailures),
    );
    let typed = reader
        .config_param_typed("general_settings")
        .await
        .unwrap_err();
    assert!(matches!(typed, TableOpsError::NoDbConnected));
    let error = reader.config_param("general_settings").await.unwrap_err();
    assert!(matches!(error, DbError::NoDbConnected));
}

#[tokio::test]
async fn a_missing_database_reports_the_failure_and_raises_one_alert() {
    let (sink, logging, _) = live_sink();
    configure_database_alerts(&sink);
    let reader = row_reader(
        Arc::new(PostgresStore { pool: None }),
        Duration::from_millis(10),
        Arc::new(ProxyLoggingFailureSink {
            logging: Arc::clone(&logging),
            redactor: default_redactor(),
        }),
    );
    let error = reader.config_param(SEEDED_NAME).await.unwrap_err();
    assert!(matches!(error, DbError::NoDbConnected));
    let messages = pending_alert_messages(&logging);
    assert_eq!(messages.len(), 1_usize);
    assert!(messages[0].contains("DB read/write call failed: "));
    assert!(messages[0].contains("No DB Connected"));
}

#[tokio::test]
async fn a_stored_decimal_alerting_threshold_is_applied_exactly() {
    let case = Case::new().await;
    let session = case.store.session().await.unwrap();
    let name = "general_settings";
    let stored = r#"{"alerting_args": {"daily_report_frequency": 60.0, "daily_spend_per_user_threshold": 1.50}}"#;
    let values: &[&(dyn ToSql + Sync)] = &[&name, &stored];
    session.execute(INSERT_CONFIG_SQL, values).await.unwrap();
    drop(session);
    let reader = row_reader(
        Arc::clone(&case.store),
        Duration::from_millis(10),
        Arc::new(NoFailures),
    );
    let row = reader.config_param(name).await.unwrap().unwrap();
    let Some(args) = row.get("alerting_args") else {
        panic!("the stored alerting_args field is present");
    };
    let Some(stored_threshold) = args.get("daily_spend_per_user_threshold") else {
        panic!("the stored threshold field is present");
    };
    assert_eq!(stored_threshold.to_string(), "1.50");
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::AlertingArgs(args.clone()));
    assert_eq!(logging.alerting_args().daily_report_frequency, 60);
    let threshold = logging
        .alerting_args()
        .daily_user_spend_threshold
        .expect("the stored threshold is applied");
    let expected: Decimal = "1.50".parse().unwrap();
    assert_eq!(threshold, expected);
    assert_eq!(threshold.to_string(), "1.50");
    drop(reader);
    case.close().await;
}

#[tokio::test]
async fn a_failed_row_read_raises_the_configured_database_alert() {
    let case = Case::new().await;
    case.store.pool.as_ref().unwrap().close();
    let (sink, logging, _) = live_sink();
    configure_database_alerts(&sink);
    let reader = row_reader(
        Arc::clone(&case.store),
        Duration::from_millis(250),
        Arc::new(ProxyLoggingFailureSink {
            logging: Arc::clone(&logging),
            redactor: default_redactor(),
        }),
    );
    let error = reader.config_param(SEEDED_NAME).await.unwrap_err();
    assert!(is_native_transport_error(&error));
    assert!(is_row_transport_failure(&error));
    assert!(matches!(
        error,
        DbError::Pool {
            source: PoolFailure {
                driver: PoolError::Closed
            }
        }
    ));
    let messages = pending_alert_messages(&logging);
    assert_eq!(messages.len(), 1_usize);
    assert!(messages[0].contains("DB read/write call failed: "));
    assert!(messages[0].contains("get_generic_data"));
    assert!(messages[0].contains("database pool unavailable"));
    drop(reader);
    case.close().await;
}

#[tokio::test]
async fn a_database_update_switches_failure_alerts_on_and_off_for_the_same_reader() {
    let (sink, logging, _) = live_sink();
    configure_database_alerts(&sink);
    let reader = row_reader(
        Arc::new(PostgresStore { pool: None }),
        Duration::from_millis(10),
        Arc::new(ProxyLoggingFailureSink {
            logging: Arc::clone(&logging),
            redactor: default_redactor(),
        }),
    );
    sink.apply(RuntimeEffect::AlertTypes(parse(r#"["budget_alerts"]"#)));
    let disabled_error = reader.config_param(SEEDED_NAME).await.unwrap_err();
    assert!(matches!(disabled_error, DbError::NoDbConnected));
    assert!(pending_alert_messages(&logging).is_empty());

    sink.apply(RuntimeEffect::AlertTypes(parse(r#"["db_exceptions"]"#)));
    let enabled_error = reader.config_param(SEEDED_NAME).await.unwrap_err();
    assert!(matches!(enabled_error, DbError::NoDbConnected));
    assert_eq!(pending_alert_messages(&logging).len(), 1_usize);

    sink.apply(RuntimeEffect::AlertTypes(parse(r#"["budget_alerts"]"#)));
    let disabled_again_error = reader.config_param(SEEDED_NAME).await.unwrap_err();
    assert!(matches!(disabled_again_error, DbError::NoDbConnected));
    assert_eq!(pending_alert_messages(&logging).len(), 1_usize);

    sink.apply(RuntimeEffect::AlertTypes(parse(r#"["db_exceptions"]"#)));
    sink.apply(RuntimeEffect::Alerting(Vec::new()));
    let no_destination_error = reader.config_param(SEEDED_NAME).await.unwrap_err();
    assert!(matches!(no_destination_error, DbError::NoDbConnected));
    assert_eq!(pending_alert_messages(&logging).len(), 1_usize);

    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::String(
        "slack".to_owned(),
    )]));
    let reenabled_error = reader.config_param(SEEDED_NAME).await.unwrap_err();
    assert!(matches!(reenabled_error, DbError::NoDbConnected));
    assert_eq!(pending_alert_messages(&logging).len(), 2_usize);
}

#[tokio::test]
async fn a_sentry_only_database_alert_reports_the_missing_sentry_sdk() {
    let (logs, _guard) = capture_logs();
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::String(
        "sentry".to_owned(),
    )]));
    sink.apply(RuntimeEffect::AlertTypes(parse(r#"["db_exceptions"]"#)));
    let failures = ProxyLoggingFailureSink {
        logging: Arc::clone(&logging),
        redactor: default_redactor(),
    };
    let error = TableOpsError::<Infallible>::NoDbConnected;
    let failure = failures.record(TableFailureEvent {
        call_type: OperationCallType::GetGenericData,
        error: &error,
        traceback: String::new(),
        duration: Duration::from_millis(5),
    });
    failure.await;
    assert_eq!(logging.alerting(), Some(vec![AlertDestination::Sentry]));
    assert!(pending_alert_messages(&logging).is_empty());
    let text = logs.contents();
    assert!(
        text.contains(
            "the db failure alert could not be sent: Missing SENTRY_DSN from environment"
        )
    );
}
