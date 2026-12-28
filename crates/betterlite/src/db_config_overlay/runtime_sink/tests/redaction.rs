use std::convert::Infallible;
use std::error::Error as _;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::WebhookUrl;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::table_ops::{
    FailureSink as _, OperationCallType, TableFailureEvent, TableOpsError,
};
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_logging::testing::proxy_logging;
use secrecy::ExposeSecret as _;

use super::super::alerting::{AlertingError, AlertingInput, convert};
use super::super::redaction::AlertRedactor;
use super::super::{ProxyLoggingAlerts, ProxyLoggingFailureSink};
use super::{
    configure_database_alerts, default_redactor, live_sink, parse, pending_alert_messages,
};
use crate::config_boot::alerting::load_alerting_settings;
use crate::config_boot::test_support::capture_logs;
use crate::db_config_overlay::state::{RuntimeEffect, RuntimeSink as _};

const SECRET_TOKEN: &str = "sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SLACK_BOT_TOKEN: &str = concat!(
    "xox",
    "b-123456789012-123456789012-abcdefghijklmnopqrstuvwx"
);
const HTTPS_WEBHOOK: &str = concat!(
    "https://hooks.slack",
    ".com/services/T00000000",
    "/B00000000/XXXXXXXXXXXXXXXXXXXXXXXX"
);
const BARE_SLACK_PATH: &str = concat!(
    "hooks.slack",
    ".com/services/T00000000",
    "/B00000000/YYYYYYYYYYYYYYYYYYYYYYYY"
);
const BARE_SERVICES_PATH: &str =
    concat!("/services/T00000000", "/B00000000/ZZZZZZZZZZZZZZZZZZZZZZZZ");
const TYPO_DESTINATION: &str = "slak";
const ALERTING_LIST: [&str; 10] = [
    "slack",
    HTTPS_WEBHOOK,
    "email",
    BARE_SLACK_PATH,
    BARE_SERVICES_PATH,
    "ms_teams",
    SLACK_BOT_TOKEN,
    "sentry",
    TYPO_DESTINATION,
    "webhook",
];

fn assert_unsupported_position(text: &str, position: usize) {
    let expected = format!("[Non-Blocking Error] alerting destination {position} is not supported");
    assert!(text.contains(&expected), "missing {expected}");
}

fn assert_unsupported_positions_are_reported(text: &str) {
    assert_unsupported_position(text, 2);
    assert_unsupported_position(text, 4);
    assert_unsupported_position(text, 5);
    assert_unsupported_position(text, 7);
    assert_unsupported_position(text, 9);
}

fn assert_destination_texts_are_absent(text: &str) {
    assert!(!text.contains("hooks.slack.com"), "slack host is logged");
    assert!(!text.contains("/services/"), "services path is logged");
    assert!(!text.contains("xoxb-"), "slack token is logged");
    assert!(!text.contains(HTTPS_WEBHOOK), "webhook URL is logged");
    assert!(!text.contains(BARE_SLACK_PATH), "bare slack path is logged");
    assert!(
        !text.contains(BARE_SERVICES_PATH),
        "bare services path is logged"
    );
    assert!(!text.contains(SLACK_BOT_TOKEN), "bot token is logged");
    assert!(
        !text.contains(TYPO_DESTINATION),
        "typo destination is logged"
    );
}

#[test]
fn unsupported_destination_errors_report_only_the_configured_position() {
    let names: Vec<String> = ALERTING_LIST
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let input = AlertingInput {
        alerting: Some(names.as_slice()),
        alerting_threshold: None,
        alert_types: None,
        alerting_args: None,
        alert_to_webhook_url: None,
        alert_type_config: None,
    };
    let converted = convert(&input).unwrap();
    let errors: Vec<String> = converted
        .unsupported
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        errors,
        vec![
            "alerting destination 2 is not supported".to_owned(),
            "alerting destination 4 is not supported".to_owned(),
            "alerting destination 5 is not supported".to_owned(),
            "alerting destination 7 is not supported".to_owned(),
            "alerting destination 9 is not supported".to_owned(),
        ]
    );
}

fn assert_supported_destinations(logging: &ProxyLogging) {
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
async fn unsupported_destinations_report_positions_without_text_in_the_runtime_sink_log() {
    let (logs, _guard) = capture_logs();
    let (sink, logging, _) = live_sink();
    let names = ALERTING_LIST
        .iter()
        .map(|name| JsonValue::String((*name).to_owned()))
        .collect();
    sink.apply(RuntimeEffect::Alerting(names));
    assert_supported_destinations(&logging);
    let text = logs.contents();
    assert_unsupported_positions_are_reported(&text);
    assert_destination_texts_are_absent(&text);
}

#[tokio::test]
async fn unsupported_destinations_report_positions_without_text_in_the_alerting_port_log() {
    let (logs, _guard) = capture_logs();
    let logging = proxy_logging().unwrap().logging;
    let alerts = ProxyLoggingAlerts {
        logging: Arc::clone(&logging),
    };
    let settings = parse(&format!(
        r#"{{"alerting":["slack","{HTTPS_WEBHOOK}","email","{BARE_SLACK_PATH}","{BARE_SERVICES_PATH}","ms_teams","{SLACK_BOT_TOKEN}","sentry","{TYPO_DESTINATION}","webhook"]}}"#
    ));
    load_alerting_settings(&settings, &alerts).unwrap();
    assert_supported_destinations(&logging);
    let text = logs.contents();
    assert_unsupported_positions_are_reported(&text);
    assert_destination_texts_are_absent(&text);
}

async fn record_retrying_failure(failures: &ProxyLoggingFailureSink) {
    let error = TableOpsError::<Infallible>::NoDbConnected;
    failures
        .record(TableFailureEvent {
            call_type: OperationCallType::GetGenericData,
            error: &error,
            traceback: "retrying sk-abcdefgh".to_owned(),
            duration: Duration::from_millis(5),
        })
        .await;
}

#[tokio::test]
async fn a_configured_redactor_redacts_failure_alerts() {
    let (logs, _guard) = capture_logs();
    let (sink, logging, _) = live_sink();
    configure_database_alerts(&sink);
    let failures = ProxyLoggingFailureSink {
        logging: Arc::clone(&logging),
        redactor: Arc::new(AlertRedactor::new(8)),
    };
    record_retrying_failure(&failures).await;
    let text = logs.contents();
    assert!(!text.contains("sk-abcdefgh"));
    assert!(!text.contains("Missing SENTRY_DSN"));
    let messages = pending_alert_messages(&logging);
    assert_eq!(messages.len(), 1_usize);
    assert!(!messages[0].contains("sk-abcdefgh"));
    assert!(messages[0].contains("REDACTED"));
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
async fn a_malformed_webhook_boot_error_redacts_its_token_in_debug() {
    let logging = proxy_logging().unwrap().logging;
    let alerts = ProxyLoggingAlerts {
        logging: Arc::clone(&logging),
    };
    let leaked = format!("https://example.test/hook?token={SECRET_TOKEN}");
    let settings = parse(&format!(
        r#"{{"alerting":["slack"],"alert_to_webhook_url":"{leaked}"}}"#
    ));
    let error = load_alerting_settings(&settings, &alerts).unwrap_err();
    assert_eq!(error.to_string(), "updating the alerting settings failed");
    let debug = format!("{error:?}");
    assert!(debug.contains("AlertingError::Parse"));
    assert!(debug.contains("alert_to_webhook_url"));
    assert!(debug.contains("REDACTED"));
    assert!(!debug.contains(SECRET_TOKEN));
    assert!(!debug.contains("hook?token"));
    let source = error.source().expect("the alerting error is the source");
    let parse_error = source
        .downcast_ref::<AlertingError>()
        .expect("the source is the typed alerting error");
    assert!(matches!(
        parse_error,
        AlertingError::Parse { field, .. } if *field == "alert_to_webhook_url"
    ));
    assert!(parse_error.source().is_some());
    assert_eq!(logging.alerting(), None);
}

#[tokio::test]
async fn a_non_object_alerting_args_boot_error_redacts_its_token_in_debug() {
    let logging = proxy_logging().unwrap().logging;
    let alerts = ProxyLoggingAlerts {
        logging: Arc::clone(&logging),
    };
    let leaked = format!("https://example.test/hook?token={SECRET_TOKEN}");
    let settings = parse(&format!(
        r#"{{"alerting":["slack"],"alerting_args":"{leaked}"}}"#
    ));
    let error = load_alerting_settings(&settings, &alerts).unwrap_err();
    let debug = format!("{error:?}");
    assert!(debug.contains("AlertingError::Parse"));
    assert!(debug.contains("alerting_args"));
    assert!(!debug.contains(SECRET_TOKEN));
    assert!(!debug.contains("hook?token"));
    let source = error.source().expect("the alerting error is the source");
    let parse_error = source
        .downcast_ref::<AlertingError>()
        .expect("the source is the typed alerting error");
    assert!(matches!(
        parse_error,
        AlertingError::Parse { field, .. } if *field == "alerting_args"
    ));
    assert!(
        parse_error
            .source()
            .and_then(|cause| cause.downcast_ref::<serde_json::Error>())
            .is_some()
    );
}

#[tokio::test]
async fn the_failure_sink_redacts_secret_diagnostics_for_database_alerts() {
    let (sink, logging, _) = live_sink();
    configure_database_alerts(&sink);
    let failures = ProxyLoggingFailureSink {
        logging: Arc::clone(&logging),
        redactor: default_redactor(),
    };
    let error = TableOpsError::<Infallible>::MissingAttribute {
        name: SECRET_TOKEN.to_owned(),
    };
    let traceback = format!("LiteLLM Prisma Client Exception get_generic_data: {SECRET_TOKEN}");
    let failure = failures.record(TableFailureEvent {
        call_type: OperationCallType::GetGenericData,
        error: &error,
        traceback,
        duration: Duration::from_millis(40),
    });
    failure.await;
    let messages = pending_alert_messages(&logging);
    assert_eq!(messages.len(), 1_usize);
    assert!(!messages[0].contains(SECRET_TOKEN));
    assert!(messages[0].contains("REDACTED"));
}
