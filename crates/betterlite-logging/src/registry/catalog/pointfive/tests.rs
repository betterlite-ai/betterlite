#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use indexmap::IndexMap;
use tokio::sync::{Barrier, Mutex as AsyncMutex};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::aws_credentials::tests::NoAwsCredentials;
use crate::callback_logger::event::LoggerEvent;
use crate::fields::payload::StandardLoggingPayload;
use crate::finops::pointfive::logger::error::PointFiveError;
use crate::registry::catalog::otel::shared::SharedOtel;
use crate::registry::catalog::tests::PrivacyReads;
use crate::registry::catalog::{CatalogError, CatalogInputs, CatalogSources, LoggerCatalog};
use crate::registry::error::RegistryError;
use crate::sqs_logging::health::HEALTH_CHECK_PAYLOAD;

use super::{CALLBACK_NAME, build};

const KEY_VARIABLE: &str = "POINTFIVE_API_KEY";
const LISTED: &str = "  callbacks:\n    - pointfive\n";
const RESOLVERS: usize = 8;

fn inputs(extra: &str) -> CatalogInputs {
    let source =
        format!("litellm_settings:\n  pointfive_params:\n    api_url: http://127.0.0.1:9\n{extra}");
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

fn environment_only(pairs: &[(&str, &str)]) -> LiveSecrets {
    let variables: BTreeMap<String, String> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(variables)),
    }
}

fn key_reads(reader: &RecordingReader) -> usize {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|name| name.as_str() == KEY_VARIABLE)
        .count()
}

async fn wait_for_reads(reader: &RecordingReader, count: usize) {
    let waited = timeout(Duration::from_secs(10), async {
        while key_reads(reader) < count {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    waited.expect("the logger read the key again");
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

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_without_live_secrets_is_unavailable() {
    let catalog = LoggerCatalog::new(inputs(&format!("    api_key: configured-key\n{LISTED}")));
    assert!(matches!(
        catalog.resolve_logger(CALLBACK_NAME),
        Err(RegistryError::UnavailableAdapter { name }) if name == CALLBACK_NAME
    ));
    assert!(catalog.in_memory_loggers().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_init_refuses_a_missing_key() {
    let inputs = inputs(LISTED);
    let error = build(
        &inputs,
        None,
        &SharedOtel::new(&inputs),
        &mut Vec::new(),
        Some(&environment_only(&[])),
    )
    .err()
    .expect("the key is missing");
    assert!(matches!(
        &error,
        CatalogError::Init { message } if *message == PointFiveError::MissingApiKey.to_string()
    ));
    assert_eq!(inputs.tracker.len(), 0);
    let catalog = CatalogSources::from(inputs).with_pointfive(environment_only(&[]));
    assert!(catalog.resolve_logger(CALLBACK_NAME).unwrap().is_none());
    assert!(catalog.in_memory_loggers().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_init_rejects_a_lookup_error_without_using_the_fallback() {
    let inputs = inputs(&format!(
        "    api_key: os.environ/oidc/circleci/audience\n{LISTED}"
    ));
    let secrets = environment_only(&[(KEY_VARIABLE, "pf-fallback")]);
    let error = build(
        &inputs,
        None,
        &SharedOtel::new(&inputs),
        &mut Vec::new(),
        Some(&secrets),
    )
    .err()
    .expect("the referenced token is absent");
    let expected = PointFiveError::Secret(SecretLookupError::CircleCiTokenMissing);
    assert!(matches!(error, CatalogError::Init { message } if message == expected.to_string()));
    let catalog = CatalogSources::from(inputs).with_pointfive(secrets);
    assert!(catalog.resolve_logger(CALLBACK_NAME).unwrap().is_none());
    assert!(catalog.in_memory_loggers().is_empty());
    assert_eq!(catalog.inputs.tracker.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_named_only_by_a_key_runs_the_init_check() {
    let refused = CatalogSources::from(inputs("")).with_pointfive(environment_only(&[]));
    assert!(refused.resolve_logger(CALLBACK_NAME).unwrap().is_none());
    let built = CatalogSources::from(inputs(""))
        .with_pointfive(environment_only(&[(KEY_VARIABLE, "pf-key")]));
    let logger = built
        .resolve_logger(CALLBACK_NAME)
        .unwrap()
        .expect("the key resolves at init");
    assert_eq!(logger.callback_name(), CALLBACK_NAME);
    assert_eq!(built.in_memory_loggers().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_resolves_once_and_rereads_per_flush() {
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(KEY_VARIABLE.to_owned(), "pf-vault-key".to_owned());
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![KEY_VARIABLE.to_owned()]),
        Arc::default(),
    );
    let extra = format!("    batch_size: 1\n    max_upload_retries: 1\n{LISTED}");
    let catalog = CatalogSources::from(inputs(&extra)).with_pointfive(secrets);
    let first = catalog
        .resolve_logger(CALLBACK_NAME)
        .unwrap()
        .expect("the key resolves at init");
    // The periodic task also pings at startup. Wait for it before measuring the second resolution.
    wait_for_reads(&reader, 2).await;
    assert_eq!(key_reads(&reader), 2);
    let second = catalog
        .resolve_logger(CALLBACK_NAME)
        .unwrap()
        .expect("the built logger comes back");
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(catalog.in_memory_loggers().len(), 1);
    assert_eq!(key_reads(&reader), 2);
    first
        .async_log_success_event(event())
        .await
        .expect("the event is queued");
    wait_for_reads(&reader, 3).await;
    catalog.inputs.shutdown.cancel();
    catalog.inputs.tracker.close();
    timeout(Duration::from_secs(10), catalog.inputs.tracker.wait())
        .await
        .expect("the periodic and batch tasks finish");
    assert_eq!(key_reads(&reader), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_hands_back_the_logger_already_in_memory() {
    let inputs = inputs(LISTED);
    let shared = SharedOtel::new(&inputs);
    let mut in_memory = Vec::new();
    let first = build(
        &inputs,
        None,
        &shared,
        &mut in_memory,
        Some(&environment_only(&[(KEY_VARIABLE, "pf-key")])),
    )
    .expect("the key resolves at init");
    in_memory.push(Arc::clone(&first));
    let reader = Arc::new(RecordingReader::default());
    let unanswered = live_with_reader(
        Arc::clone(&reader),
        Some(vec![KEY_VARIABLE.to_owned()]),
        Arc::default(),
    );
    let second = build(&inputs, None, &shared, &mut in_memory, Some(&unanswered))
        .expect("the logger in memory comes back without an init read");
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(key_reads(&reader), 0);
    assert_eq!(inputs.tracker.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pointfive_concurrent_first_resolutions_share_one_logger() {
    let inputs = inputs(&format!("    api_key: configured-key\n{LISTED}"));
    let tracker = inputs.tracker.clone();
    let catalog = Arc::new(CatalogSources::from(inputs).with_pointfive(environment_only(&[])));
    let barrier = Arc::new(Barrier::new(RESOLVERS));
    let resolutions = (0..RESOLVERS)
        .map(|_| {
            let racing = Arc::clone(&catalog);
            let start = Arc::clone(&barrier);
            async move {
                start.wait().await;
                racing
                    .resolve_logger(CALLBACK_NAME)
                    .unwrap()
                    .expect("the configured key passes the init check")
            }
        })
        .collect::<JoinSet<_>>();
    let loggers = timeout(Duration::from_secs(10), resolutions.join_all())
        .await
        .expect("the resolutions finish");
    let first = loggers.first().expect("every resolution answers");
    assert_eq!(loggers.len(), RESOLVERS);
    assert!(loggers.iter().all(|logger| Arc::ptr_eq(logger, first)));
    assert_eq!(catalog.in_memory_loggers().len(), 1);
    assert_eq!(tracker.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_logger_reads_the_configured_redaction_flag() {
    let inputs = inputs(&format!(
        "    api_key: configured-key\n    turn_off_message_logging: true\n{LISTED}"
    ));
    let logger = build(
        &inputs,
        None,
        &SharedOtel::new(&inputs),
        &mut Vec::new(),
        Some(&environment_only(&[])),
    )
    .expect("the configured key passes the init check");
    assert!(logger.turn_off_message_logging());
    assert_eq!(inputs.tracker.len(), 1);
}

#[tokio::test]
async fn pointfive_on_a_current_thread_runtime_answers_init() {
    let inputs = inputs(&format!("    api_key: configured-key\n{LISTED}"));
    let error = build(
        &inputs,
        None,
        &SharedOtel::new(&inputs),
        &mut Vec::new(),
        Some(&environment_only(&[])),
    )
    .err()
    .expect("block_in_place cannot run here");
    assert!(matches!(
        error,
        CatalogError::Init { message } if message.contains("multi-thread tokio runtime")
    ));
    assert_eq!(inputs.tracker.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_reads_catalog_privacy_for_each_event() {
    let privacy = Arc::new(PrivacyReads::default());
    let catalog = CatalogSources {
        inputs: inputs(LISTED),
        privacy: Arc::<PrivacyReads>::clone(&privacy),
    }
    .with_pointfive(environment_only(&[(KEY_VARIABLE, "pf-key")]));
    let logger = catalog.resolve_logger(CALLBACK_NAME).unwrap().unwrap();
    assert_eq!(privacy.0.load(Ordering::SeqCst), 0);
    logger.async_log_failure_event(event()).await.unwrap();
    assert_eq!(privacy.0.load(Ordering::SeqCst), 1);
    logger.async_log_success_event(event()).await.unwrap();
    assert_eq!(privacy.0.load(Ordering::SeqCst), 2);
    catalog.inputs.shutdown.cancel();
}
