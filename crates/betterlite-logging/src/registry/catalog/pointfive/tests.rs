#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::addr_eq;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use indexmap::IndexMap;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::aws_credentials::tests::NoAwsCredentials;
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::event::LoggerEvent;
use crate::fields::payload::StandardLoggingPayload;
use crate::finops::pointfive::logger::error::PointFiveError;
use crate::registry::catalog::connected::ConnectedArms as _;
use crate::registry::catalog::otel::shared::SharedOtel;
use crate::registry::catalog::{CatalogError, CatalogInputs, LoggerCatalog};
use crate::registry::error::RegistryError;
use crate::sqs_logging::health::HEALTH_CHECK_PAYLOAD;

use super::{CALLBACK_NAME, build};

const LOCAL_API_URL: &str = "http://127.0.0.1:9";
const LISTED: &str = "  callbacks:\n    - pointfive\n";
const KEY_VARIABLE: &str = "POINTFIVE_API_KEY";

fn configured(extra: &str) -> CatalogInputs {
    let source = format!(
        "litellm_settings:\n  pointfive_params:\n    api_url: {LOCAL_API_URL}\n    max_upload_retries: 1\n{extra}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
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

fn live(variables: &[(&str, &str)]) -> LiveSecrets {
    let environment: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    }
}

fn built(
    inputs: &CatalogInputs,
    secrets: &LiveSecrets,
) -> Result<Arc<dyn CallbackLogger>, CatalogError> {
    build(
        inputs,
        None,
        &SharedOtel::new(inputs),
        &mut Vec::new(),
        Some(secrets),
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

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().expect("the reads lock").clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_logger_builds_from_the_configured_key() {
    let inputs = configured(&format!("    api_key: configured-key\n{LISTED}"));
    let logger = built(&inputs, &live(&[])).expect("the logger builds");
    assert_eq!(logger.callback_name(), CALLBACK_NAME);
    assert_eq!(inputs.tracker.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_logger_builds_from_the_environment_key() {
    let inputs = configured(LISTED);
    let logger = built(&inputs, &live(&[(KEY_VARIABLE, "environment-key")]))
        .expect("the environment key resolves");
    assert_eq!(logger.callback_name(), CALLBACK_NAME);
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_logger_reads_the_configured_redaction_flag() {
    let inputs = configured(&format!(
        "    api_key: configured-key\n    turn_off_message_logging: true\n{LISTED}"
    ));
    let logger = built(&inputs, &live(&[])).expect("the logger builds");
    assert!(logger.turn_off_message_logging());
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_logger_buffers_the_events_it_is_given() {
    let inputs = configured(&format!("    api_key: configured-key\n{LISTED}"));
    let logger = built(&inputs, &live(&[])).expect("the logger builds");
    logger
        .async_log_success_event(event())
        .await
        .expect("the event is queued");
    logger
        .async_log_failure_event(event())
        .await
        .expect("the event is queued");
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_without_live_secrets_is_unavailable() {
    let catalog = LoggerCatalog::new(configured(&format!(
        "    api_key: configured-key\n{LISTED}"
    )));
    assert!(matches!(
        catalog.resolve_logger(CALLBACK_NAME),
        Err(RegistryError::UnavailableAdapter { name }) if name == CALLBACK_NAME
    ));
    assert!(catalog.in_memory_loggers().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_init_refuses_a_missing_key() {
    let inputs = configured(LISTED);
    let error = built(&inputs, &live(&[]))
        .err()
        .expect("the key is missing");
    assert!(
        matches!(
            &error,
            CatalogError::Init { message } if *message == PointFiveError::MissingApiKey.to_string()
        ),
        "{error}"
    );
    assert_eq!(inputs.tracker.len(), 0);
    let catalog = LoggerCatalog::new(configured("")).with_pointfive(live(&[]));
    let resolved = catalog
        .resolve_logger(CALLBACK_NAME)
        .expect("an init error is non-blocking");
    assert!(resolved.is_none());
    assert!(catalog.in_memory_loggers().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_resolves_once_and_rereads_per_flush() {
    let recording = Arc::new(RecordingReader::default());
    recording
        .answers
        .lock()
        .expect("the answers lock")
        .insert(KEY_VARIABLE.to_owned(), "pf-vault-key".to_owned());
    let secrets = live_with_reader(
        Arc::clone(&recording),
        Some(vec![KEY_VARIABLE.to_owned()]),
        Arc::default(),
    );
    let catalog = LoggerCatalog::new(configured(&format!("    batch_size: 1\n{LISTED}")))
        .with_pointfive(secrets);
    let first = catalog
        .resolve_logger(CALLBACK_NAME)
        .expect("pointfive is available")
        .expect("the vault key passes the init check");
    let second = catalog
        .resolve_logger(CALLBACK_NAME)
        .expect("pointfive is available")
        .expect("the built logger is handed back");
    assert!(addr_eq(Arc::as_ptr(&first), Arc::as_ptr(&second)));
    assert_eq!(reads(&recording), vec![KEY_VARIABLE.to_owned()]);
    assert_eq!(catalog.in_memory_loggers().len(), 1);
    first
        .async_log_success_event(event())
        .await
        .expect("the event is queued");
    let reread = async {
        while reads(&recording).len() < 2 {
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(Duration::from_secs(5), reread)
        .await
        .expect("the flush builds its own upload client");
}

#[tokio::test]
async fn pointfive_on_a_current_thread_runtime_answers_init() {
    let inputs = configured(&format!("    api_key: configured-key\n{LISTED}"));
    let error = built(&inputs, &live(&[]))
        .err()
        .expect("block_in_place cannot run on a current-thread runtime");
    assert!(
        matches!(&error, CatalogError::Init { message } if message.contains("multi-thread")),
        "{error}"
    );
}
