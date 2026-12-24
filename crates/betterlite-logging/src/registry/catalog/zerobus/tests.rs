#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::aws_credentials::tests::NoAwsCredentials;
use crate::registry::catalog::otel::shared::SharedOtel;
use crate::registry::catalog::{CatalogError, CatalogInputs, LoggerCatalog};
use crate::registry::error::RegistryError;

use super::build;

const CONFIGURED: &str = "callback_settings:\n  zerobus:\n    server_endpoint: \"https://1234567890123456.zerobus.us-west-2.cloud.databricks.com\"\n    workspace_url: \"https://dbc-1a2b3c4d.cloud.databricks.com\"\n    client_id: sp-client-id\n    client_secret: sp-client-secret\n    table_name: main.litellm.traces\n";

fn inputs(source: &str) -> CatalogInputs {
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
        env: Arc::new(BTreeMap::<String, String>::new()),
        callback_settings,
        tracker: TaskTracker::new(),
        shutdown: CancellationToken::new(),
    }
}

fn live(pairs: &[(&str, &str)]) -> LiveSecrets {
    let environment: BTreeMap<String, String> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    }
}

fn refusal(inputs: &CatalogInputs, secrets: &LiveSecrets) -> String {
    let built = build(
        inputs,
        None,
        &SharedOtel::new(inputs),
        &mut Vec::new(),
        Some(secrets),
    );
    match built.err().expect("the build refuses") {
        CatalogError::Init { message } => message,
        CatalogError::Unavailable { name } => panic!("{name} was unavailable, not refused"),
    }
}

async fn shutdown(inputs: &CatalogInputs) {
    inputs.shutdown.cancel();
    inputs.tracker.close();
    timeout(Duration::from_secs(1), inputs.tracker.wait())
        .await
        .expect("the periodic flush stops on shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_logger_builds_the_zerobus_logger() {
    let catalog = LoggerCatalog::new(inputs(CONFIGURED)).with_zerobus(live(&[]));
    let logger = catalog
        .resolve_logger("zerobus")
        .expect("zerobus is available")
        .expect("the logger builds");
    assert_eq!(logger.callback_name(), "zerobus");
    assert_eq!(catalog.inputs.tracker.len(), 1);
    shutdown(&catalog.inputs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_logger_reads_the_environment_settings() {
    let secrets = live(&[
        (
            "ZEROBUS_SERVER_ENDPOINT",
            "https://1234567890123456.zerobus.us-west-2.cloud.databricks.com",
        ),
        (
            "ZEROBUS_WORKSPACE_URL",
            "https://dbc-1a2b3c4d.cloud.databricks.com",
        ),
        ("ZEROBUS_CLIENT_ID", "sp-client-id"),
        ("ZEROBUS_CLIENT_SECRET", "sp-client-secret"),
    ]);
    let source = "callback_settings:\n  zerobus:\n    table_name: main.litellm.traces\n";
    let catalog = LoggerCatalog::new(inputs(source)).with_zerobus(secrets);
    let logger = catalog
        .resolve_logger("zerobus")
        .expect("zerobus is available")
        .expect("the live map completes the connection");
    assert_eq!(logger.callback_name(), "zerobus");
    shutdown(&catalog.inputs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_logger_reports_the_message_logging_setting() {
    let configured = format!("{CONFIGURED}    turn_off_message_logging: true\n");
    let catalog = LoggerCatalog::new(inputs(&configured)).with_zerobus(live(&[]));
    let logger = catalog
        .resolve_logger("zerobus")
        .expect("zerobus is available")
        .expect("the logger builds");
    assert!(logger.turn_off_message_logging());
    shutdown(&catalog.inputs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_logger_requires_the_connection_settings() {
    let message = refusal(&inputs(""), &live(&[]));
    assert!(message.contains("ZEROBUS_SERVER_ENDPOINT"), "{message}");
}

#[tokio::test]
async fn callback_logger_refuses_an_unknown_setting() {
    let source = "callback_settings:\n  zerobus:\n    bogus_setting: 1\n";
    let message = refusal(&inputs(source), &live(&[]));
    assert!(message.contains("bogus_setting"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_logger_refuses_a_table_that_is_not_fully_qualified() {
    let configured = CONFIGURED.replace("main.litellm.traces", "main.traces");
    let message = refusal(&inputs(&configured), &live(&[]));
    assert!(message.contains("main.traces"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_logger_refuses_a_non_numeric_workspace_id() {
    let configured = CONFIGURED.replace(
        "https://1234567890123456.zerobus.us-west-2.cloud.databricks.com",
        "https://dbc-1a2b3c4d.zerobus.us-west-2.cloud.databricks.com",
    );
    let message = refusal(&inputs(&configured), &live(&[]));
    assert!(message.contains("dbc-1a2b3c4d"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn zerobus_init_refuses_missing_connection_settings() {
    let catalog = LoggerCatalog::new(inputs("")).with_zerobus(live(&[]));
    let shared = SharedOtel::new(&catalog.inputs);
    let built = (catalog.build)(
        CallbackName::Zerobus,
        &catalog.inputs,
        None,
        &shared,
        &mut Vec::new(),
    );
    assert!(matches!(
        built.err(),
        Some(CatalogError::Init { message }) if message.contains("ZEROBUS_SERVER_ENDPOINT")
    ));
    let resolved = catalog
        .resolve_logger("zerobus")
        .expect("an init error is not a resolve error");
    assert!(resolved.is_none());
    assert!(catalog.existing("zerobus").is_none());
}

#[tokio::test]
async fn zerobus_init_on_a_current_thread_runtime_names_the_runtime() {
    let message = refusal(&inputs(CONFIGURED), &live(&[]));
    assert!(message.contains("multi-thread tokio runtime"), "{message}");
}

#[test]
fn zerobus_without_live_secrets_is_unavailable() {
    let catalog = LoggerCatalog::new(inputs(CONFIGURED));
    assert!(matches!(
        catalog.resolve_logger("zerobus"),
        Err(RegistryError::UnavailableAdapter { name }) if name == "zerobus"
    ));
}
