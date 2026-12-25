#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::{ConfigLoader, EnvironmentLookup};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::aws_credentials::tests::NoAwsCredentials;
use crate::callback_logger::event::LoggerEvent;
use crate::fields::payload::StandardLoggingPayload;
use crate::registry::catalog::connected::ConnectedArms as _;
use crate::registry::catalog::otel::shared::SharedOtel;
use crate::registry::catalog::{CatalogError, CatalogInputs, LoggerCatalog};
use crate::registry::error::RegistryError;
use crate::sqs_logging::health::HEALTH_CHECK_PAYLOAD;

use super::{CALLBACK_NAME, build, connect_pointfive};

const LOCAL_API_URL: &str = "http://127.0.0.1:9";
const LISTED: &str = "  callbacks:\n    - pointfive\n";

fn environment(pairs: &[(&str, &str)]) -> Arc<dyn EnvironmentLookup + Send + Sync> {
    let variables: BTreeMap<String, String> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Arc::new(variables)
}

fn inputs(source: &str, variables: &[(&str, &str)]) -> CatalogInputs {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the config loads");
    let callback_settings = config.sections.callback_settings.callback_settings.clone();
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("the proxy policy resolves"),
    );
    CatalogInputs {
        aws: Arc::new(NoAwsCredentials),
        config: Arc::new(config),
        http: ProxiedClient::outbound(&policy).expect("the HTTP client builds"),
        env: environment(variables),
        callback_settings,
        tracker: TaskTracker::new(),
        shutdown: CancellationToken::new(),
    }
}

fn configured(extra: &str) -> CatalogInputs {
    inputs(
        format!("litellm_settings:\n  pointfive_params:\n    api_url: {LOCAL_API_URL}\n{extra}")
            .as_str(),
        &[],
    )
}

fn event() -> Arc<LoggerEvent> {
    let payload: StandardLoggingPayload =
        serde_json::from_str(HEALTH_CHECK_PAYLOAD).expect("the dummy payload parses");
    Arc::new(LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    })
}

#[tokio::test]
async fn callback_logger_builds_from_the_configured_key() {
    let inputs = configured(&format!("    api_key: configured-key\n{LISTED}"));
    let startup = connect_pointfive(&inputs).await.expect("the key resolves");
    let client = startup
        .client
        .as_ref()
        .expect("the startup carries the client");
    assert_eq!(client.api_key.expose_secret(), "configured-key");
    let logger = build(
        &inputs,
        None,
        &SharedOtel::new(&inputs),
        &mut Vec::new(),
        Some(&startup),
    )
    .expect("the logger builds");
    assert_eq!(logger.callback_name(), CALLBACK_NAME);
    assert_eq!(inputs.tracker.len(), 1);
}

#[tokio::test]
async fn callback_logger_builds_from_the_environment_key() {
    let inputs = inputs(
        format!("litellm_settings:\n  pointfive_params:\n    api_url: {LOCAL_API_URL}\n{LISTED}")
            .as_str(),
        &[("POINTFIVE_API_KEY", "environment-key")],
    );
    let startup = connect_pointfive(&inputs)
        .await
        .expect("the environment key resolves");
    let client = startup
        .client
        .as_ref()
        .expect("the startup carries the client");
    assert_eq!(client.api_key.expose_secret(), "environment-key");
    let logger = build(
        &inputs,
        None,
        &SharedOtel::new(&inputs),
        &mut Vec::new(),
        Some(&startup),
    )
    .expect("the logger builds");
    assert_eq!(logger.callback_name(), CALLBACK_NAME);
}

#[tokio::test]
async fn a_listed_pointfive_without_a_key_refuses_at_startup() {
    let inputs = configured(LISTED);
    let error = connect_pointfive(&inputs)
        .await
        .err()
        .expect("the key is missing");
    assert!(
        matches!(
            &error,
            CatalogError::Init { message }
                if message.contains("pointfive logging requires an api key")
        ),
        "{error}"
    );
    assert_eq!(inputs.tracker.len(), 0);
    let catalog = LoggerCatalog::new(configured(LISTED));
    assert!(matches!(
        catalog.resolve_logger(CALLBACK_NAME),
        Err(RegistryError::UnavailableAdapter { name }) if name == CALLBACK_NAME
    ));
    assert!(catalog.in_memory_loggers().is_empty());
}

#[tokio::test]
async fn callback_logger_reads_the_configured_redaction_flag() {
    let inputs = configured(&format!(
        "    api_key: configured-key\n    turn_off_message_logging: true\n{LISTED}"
    ));
    let startup = connect_pointfive(&inputs).await.expect("the key resolves");
    let logger = build(
        &inputs,
        None,
        &SharedOtel::new(&inputs),
        &mut Vec::new(),
        Some(&startup),
    )
    .expect("the logger builds");
    assert!(logger.turn_off_message_logging());
}

#[tokio::test]
async fn callback_logger_buffers_the_events_it_is_given() {
    let inputs = configured(&format!("    api_key: configured-key\n{LISTED}"));
    let startup = connect_pointfive(&inputs).await.expect("the key resolves");
    let logger = build(
        &inputs,
        None,
        &SharedOtel::new(&inputs),
        &mut Vec::new(),
        Some(&startup),
    )
    .expect("the logger builds");
    logger
        .async_log_success_event(event())
        .await
        .expect("the event is queued");
    logger
        .async_log_failure_event(event())
        .await
        .expect("the event is queued");
}

#[tokio::test]
async fn a_pointfive_named_only_by_a_key_builds_without_the_startup_check() {
    let inputs = configured("");
    let startup = connect_pointfive(&inputs)
        .await
        .expect("an unlisted pointfive is not checked at startup");
    let catalog = LoggerCatalog::new(inputs).with_pointfive(startup);
    let logger = catalog
        .resolve_logger(CALLBACK_NAME)
        .expect("the name is available")
        .expect("the logger builds without a key");
    assert_eq!(logger.callback_name(), CALLBACK_NAME);
    assert_eq!(catalog.in_memory_loggers().len(), 1);
}
