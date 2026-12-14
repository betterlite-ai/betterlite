#![cfg(test)]

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use betterlite_config::sections::alert_settings::types::{
    AlertType, AlertTypeConfig, DEFAULT_ALERT_TYPES, DEFAULT_DAILY_REPORT_FREQUENCY,
};
use betterlite_config::sections::alert_settings::webhooks::WebhookUrl;
use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::rows::RowError;
use betterlite_db::table_ops::{
    FailureFuture, FailureSink, OperationCallType, TableFailureEvent, TableOpsError,
};
use betterlite_db::tool_spend::RetryPause;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_logging::testing::proxy_logging;
use betterlite_server_guardrails::failure_hook::alerts::ProxyAlerts;
use betterlite_server_guardrails::failure_hook::ports::{
    AlertType as HookAlertType, AlertingClient, BudgetAlertKind, CallInfo, Clock, FailureService,
    ServiceLogging, SlackAlert, SlackAlerting, UsageCache,
};
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use chrono::{DateTime, FixedOffset, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool, PoolError, Runtime, TimeoutType};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;
use tokio_util::task::TaskTracker;

use super::rows::table_error;
use super::{DatabaseConfigRows, LiveRuntimeSink, ProxyAlertsFailureSink, ProxyLoggingAlerts};
use crate::config_boot::alerting::load_alerting_settings;
use crate::config_boot::test_support::capture_logs;
use crate::db_config_overlay::state::{ConfigRowReader as _, RuntimeEffect, RuntimeSink as _};

const INSERT_CONFIG_SQL: &str =
    r#"INSERT INTO "LiteLLM_Config" ("param_name", "param_value") VALUES ($1, $2::text::jsonb)"#;
const SEEDED_NAME: &str = "general_settings";
const SEEDED_VALUE: &str = r#"{"master_key": "sk-db"}"#;
const RICH_NAME: &str = "litellm_settings";
const RICH_VALUE: &str = r#"{"nothing": null, "enabled": true, "ratio": 1.5, "label": "text", "items": [false, 2, null, {"deep": ["x"]}], "empty": {}}"#;
const SECRET_TOKEN: &str = "sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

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

fn live_sink() -> (LiveRuntimeSink, Arc<ProxyLogging>, Arc<RuntimeOverrides>) {
    let logging = proxy_logging().unwrap().logging;
    let overrides = Arc::new(RuntimeOverrides::default());
    let sink = LiveRuntimeSink {
        logging: Arc::clone(&logging),
        overrides: Arc::clone(&overrides),
    };
    (sink, logging, overrides)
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
        let offset = self.step.saturating_mul(*guard);
        let next = guard.saturating_add(1_u32);
        *guard = next;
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

#[derive(Default)]
struct RecordingSlack {
    messages: Mutex<Vec<String>>,
}

#[async_trait]
impl SlackAlerting for RecordingSlack {
    fn alerting_configured(&self) -> bool {
        true
    }

    async fn failed_tracking_alert(&self, _error_message: &str, _failing_model: &str) {}

    async fn budget_alerts(&self, _kind: BudgetAlertKind, _user_info: &CallInfo) {}

    async fn send_alert(&self, alert: SlackAlert<'_>) {
        self.messages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(alert.message.to_owned());
    }

    async fn response_taking_too_long(&self, _data: Option<JsonMap>) {}
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LoggedFailure {
    service: FailureService,
    duration: Duration,
    error: String,
    call_type: String,
}

#[derive(Default)]
struct RecordingService {
    calls: Mutex<Vec<LoggedFailure>>,
}

#[async_trait]
impl ServiceLogging for RecordingService {
    async fn async_service_failure_hook(
        &self,
        service: FailureService,
        duration: Duration,
        error: &str,
        call_type: &str,
    ) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(LoggedFailure {
                service,
                duration,
                error: error.to_owned(),
                call_type: call_type.to_owned(),
            });
    }
}

struct QuietUsage;

#[async_trait]
impl UsageCache for QuietUsage {
    async fn set_local(&self, _key: &str, _value: &str, _ttl: Duration) {}
}

struct AlertClock;

impl Clock for AlertClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}

fn proxy_alerts(slack: Arc<RecordingSlack>, service: Arc<RecordingService>) -> Arc<ProxyAlerts> {
    Arc::new(ProxyAlerts {
        alerting: Some(vec![AlertingClient::Slack]),
        alert_types: vec![HookAlertType::DbExceptions],
        alerting_threshold: Duration::from_secs(300),
        proxy_base_url: None,
        usage_cache: Arc::new(QuietUsage),
        slack,
        email: None,
        service_logging: service,
        sentry: None,
        redactor: Some(Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap())),
        clock: Arc::new(AlertClock),
        tasks: TaskTracker::new(),
    })
}

fn slack_messages(slack: &RecordingSlack) -> Vec<String> {
    slack
        .messages
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn service_calls(service: &RecordingService) -> Vec<LoggedFailure> {
    service
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn row_reader(store: Arc<PostgresStore>) -> DatabaseConfigRows {
    let clock: Arc<dyn WriteClock> = Arc::new(StepClock::new(Duration::from_millis(10)));
    let pause: Arc<dyn RetryPause> = Arc::new(RecordingPause::default());
    let failures: Arc<dyn FailureSink<Infallible>> = Arc::new(NoFailures);
    DatabaseConfigRows {
        store,
        clock,
        pause,
        failures,
    }
}

fn alert_reader(store: Arc<PostgresStore>, alerts: Arc<ProxyAlerts>) -> DatabaseConfigRows {
    let clock: Arc<dyn WriteClock> = Arc::new(StepClock::new(Duration::from_millis(250)));
    let pause: Arc<dyn RetryPause> = Arc::new(RecordingPause::default());
    let failures: Arc<dyn FailureSink<Infallible>> = Arc::new(ProxyAlertsFailureSink { alerts });
    DatabaseConfigRows {
        store,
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
    assert!(
        logs.contents()
            .contains("[Non-Blocking Error] the pagerduty alerting destination is not supported")
    );
}

#[tokio::test]
async fn an_unsupported_only_alerting_effect_clears_destinations_and_reports_the_name() {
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
    assert!(
        logs.contents()
            .contains("[Non-Blocking Error] the pagerduty alerting destination is not supported")
    );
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
async fn a_malformed_webhook_setting_does_not_log_its_token() {
    let (logs, _guard) = capture_logs();
    let (sink, logging, _) = live_sink();
    sink.apply(RuntimeEffect::Alerting(vec![JsonValue::String(
        "slack".to_owned(),
    )]));
    sink.apply(RuntimeEffect::AlertToWebhookUrl(parse(
        r#"{"budget_alerts": "https://example.test/valid"}"#,
    )));
    let leaked = format!("https://example.test/hook?token={SECRET_TOKEN}");
    sink.apply(RuntimeEffect::AlertToWebhookUrl(JsonValue::String(leaked)));
    let snapshot = logging.slack_alerting().snapshot();
    let Some(webhooks) = snapshot.settings.alert_to_webhook_url else {
        panic!("the previous webhook map is kept");
    };
    let Some(WebhookUrl::Single(url)) = webhooks.get(&AlertType::BudgetAlerts) else {
        panic!("the previous budget webhook is kept");
    };
    assert_eq!(url.expose_secret(), "https://example.test/valid");
    let text = logs.contents();
    assert!(text.contains("the alert_to_webhook_url setting could not be read"));
    assert!(!text.contains(SECRET_TOKEN));
    assert!(!text.contains("hook?token"));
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
fn a_validation_effect_keeps_the_stored_hosts() {
    let (sink, _, overrides) = live_sink();
    sink.apply(RuntimeEffect::UserUrlAllowedHosts(parse(
        r#"["allowed.example"]"#,
    )));
    sink.apply(RuntimeEffect::UserUrlValidation(true));
    let policy = overrides.url_policy().unwrap();
    assert!(policy.user_url_validation);
    assert_eq!(
        policy.user_url_allowed_hosts,
        vec!["allowed.example".to_owned()]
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
async fn an_alerting_port_update_failure_names_the_step() {
    let logging = proxy_logging().unwrap().logging;
    let alerts = ProxyLoggingAlerts {
        logging: Arc::clone(&logging),
    };
    let settings = parse(r#"{"alerting": ["slack"], "alert_types": "budget_alerts"}"#);
    let error = load_alerting_settings(&settings, &alerts).unwrap_err();
    assert_eq!(error.to_string(), "updating the alerting settings failed");
    assert_eq!(logging.alerting(), None);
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
    assert!(
        text.contains("[Non-Blocking Error] the pagerduty alerting destination is not supported")
    );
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
    let reader = row_reader(Arc::clone(&case.store));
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
    let reader = row_reader(Arc::new(PostgresStore { pool: None }));
    let error = reader.config_param("general_settings").await.unwrap_err();
    assert!(matches!(error, DbError::NoDbConnected));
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
    let reader = row_reader(Arc::clone(&case.store));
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
async fn an_exhausted_pool_timeout_is_a_database_transport_failure() {
    let case = Case::with_pool(1, Some(Duration::from_millis(20))).await;
    let held = case.store.session().await.unwrap();
    let reader = row_reader(Arc::clone(&case.store));
    let error = reader.config_param(SEEDED_NAME).await.unwrap_err();
    assert!(is_native_transport_error(&error));
    assert!(matches!(
        error,
        DbError::Pool {
            source: PoolFailure {
                driver: PoolError::Timeout(TimeoutType::Wait),
            },
        }
    ));
    drop(reader);
    drop(held);
    case.close().await;
}

#[test]
fn a_table_acquisition_timeout_maps_to_a_database_transport_failure() {
    let error = table_error(TableOpsError::<Infallible>::Timeout {
        operation: "acquire",
        deadline: Duration::from_secs(10),
    });
    assert!(is_native_transport_error(&error));
    assert!(matches!(
        error,
        DbError::Pool {
            source: PoolFailure {
                driver: PoolError::Timeout(TimeoutType::Wait),
            },
        }
    ));
}

#[test]
fn table_encoding_errors_keep_their_json_cause() {
    let parse_error = serde_json::from_str::<i64>("not-a-number").unwrap_err();
    let message = parse_error.to_string();
    let error = table_error(TableOpsError::<Infallible>::Encode {
        column: "param_value",
        source: parse_error,
    });
    let DbError::InvalidRecord {
        source: RowError::Json(source),
    } = error
    else {
        panic!("expected a JSON row error");
    };
    assert_eq!(source.to_string(), message);
}

#[test]
fn structural_table_errors_map_to_an_invalid_record() {
    let missing_attribute = table_error(TableOpsError::<Infallible>::MissingAttribute {
        name: "litellm_config".to_owned(),
    });
    assert!(matches!(
        missing_attribute,
        DbError::InvalidRecord {
            source: RowError::NotAnObject
        }
    ));
    let missing_field = table_error(TableOpsError::<Infallible>::MissingField {
        field: "param_name",
    });
    assert!(matches!(
        missing_field,
        DbError::InvalidRecord {
            source: RowError::NotAnObject
        }
    ));
    let wrong_type = table_error(TableOpsError::<Infallible>::WrongType {
        column: "param_value",
    });
    assert!(matches!(
        wrong_type,
        DbError::InvalidRecord {
            source: RowError::NotAnObject
        }
    ));
}

#[tokio::test]
async fn a_failed_row_read_raises_the_configured_database_alert() {
    let case = Case::new().await;
    case.store.pool.as_ref().unwrap().close();
    let slack = Arc::new(RecordingSlack::default());
    let service = Arc::new(RecordingService::default());
    let alerts = proxy_alerts(Arc::clone(&slack), Arc::clone(&service));
    let reader = alert_reader(Arc::clone(&case.store), Arc::clone(&alerts));
    let error = reader.config_param(SEEDED_NAME).await.unwrap_err();
    assert!(is_native_transport_error(&error));
    assert!(matches!(
        error,
        DbError::Pool {
            source: PoolFailure {
                driver: PoolError::Closed
            }
        }
    ));
    drop(reader);
    alerts.tasks.close();
    alerts.tasks.wait().await;
    let messages = slack_messages(&slack);
    assert_eq!(messages.len(), 1_usize);
    assert!(messages[0].starts_with("DB read/write call failed: "));
    assert!(messages[0].contains("get_generic_data"));
    assert!(messages[0].contains("database pool unavailable"));
    let calls = service_calls(&service);
    assert_eq!(calls.len(), 1_usize);
    assert_eq!(calls[0].service, FailureService::Db);
    assert_eq!(calls[0].duration, Duration::from_millis(250));
    assert_eq!(calls[0].call_type, "get_generic_data");
    assert!(calls[0].error.contains("get_generic_data"));
    assert!(calls[0].error.contains("database pool unavailable"));
    drop(alerts);
    case.close().await;
}

#[tokio::test]
async fn the_failure_sink_redacts_secret_diagnostics_for_database_alerts() {
    let slack = Arc::new(RecordingSlack::default());
    let service = Arc::new(RecordingService::default());
    let alerts = proxy_alerts(Arc::clone(&slack), Arc::clone(&service));
    let sink = ProxyAlertsFailureSink {
        alerts: Arc::clone(&alerts),
    };
    let error = TableOpsError::<Infallible>::MissingAttribute {
        name: SECRET_TOKEN.to_owned(),
    };
    let traceback = format!("LiteLLM Prisma Client Exception get_generic_data: {SECRET_TOKEN}");
    let failure = sink.record(TableFailureEvent {
        call_type: OperationCallType::GetGenericData,
        error: &error,
        traceback,
        duration: Duration::from_millis(40),
    });
    failure.await;
    alerts.tasks.close();
    alerts.tasks.wait().await;
    let messages = slack_messages(&slack);
    assert_eq!(messages.len(), 1_usize);
    assert!(!messages[0].contains(SECRET_TOKEN));
    assert!(messages[0].contains("REDACTED"));
    let calls = service_calls(&service);
    assert_eq!(calls.len(), 1_usize);
    assert_eq!(calls[0].service, FailureService::Db);
    assert_eq!(calls[0].duration, Duration::from_millis(40));
    assert_eq!(calls[0].call_type, "get_generic_data");
    assert!(!calls[0].error.contains(SECRET_TOKEN));
    assert!(calls[0].error.contains("REDACTED"));
}
