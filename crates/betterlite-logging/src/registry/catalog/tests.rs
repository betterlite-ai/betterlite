#![cfg(test)]

use std::collections::BTreeMap;
use std::io::{Result as IoResult, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use opentelemetry_sdk::trace::SdkTracerProvider;
use rstest::rstest;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Level;
use tracing::subscriber::with_default;
use tracing_subscriber::fmt::MakeWriter;

use super::otel::legacy;
use super::otel::shared::SharedOtel;
use super::otel::tests::support::catalog_inputs;
use super::{
    BaseLogger, CatalogError, CatalogInputs, CatalogSources, LoggerCatalog, logfire, otel,
};
use crate::aws_credentials::tests::NoAwsCredentials;
use crate::callback_config::{CallbackVars, FeatureFlags};
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::resolver::LoggerResolver;
use crate::logging_privacy::PrivacySource;
use crate::otel::legacy_policy::config::OpenTelemetryConfig;
use crate::otel::logger_runtime::LoggerRuntime;
use crate::otel_provider_assembly::opentelemetry_legacy_provider::ProviderSlot as _;
use crate::registry::error::RegistryError;
use crate::registry::phases::{CallbackList, CallbackPhase};
use crate::registry::{CallbackRegistry, Registration};
use crate::sqs_logging::tests::support::{event, payload_with_messages};

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Buffer {
    fn contents(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Buffer {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

impl<'writer> MakeWriter<'writer> for Buffer {
    type Writer = Self;

    fn make_writer(&'writer self) -> Self::Writer {
        self.clone()
    }
}

fn logged<T, F>(action: F) -> (T, String)
where
    F: FnOnce() -> T,
{
    let buffer = Buffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(Level::DEBUG)
        .with_writer(buffer.clone())
        .finish();
    let result = with_default(subscriber, action);
    (result, buffer.contents())
}

fn inputs() -> CatalogInputs {
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("valid proxy policy"),
    );
    CatalogInputs {
        aws: Arc::new(NoAwsCredentials),
        config: Arc::new(
            ConfigLoader {
                lookup: BTreeMap::new(),
            }
            .load("")
            .expect("valid config"),
        ),
        http: ProxiedClient::outbound(&policy).expect("http client"),
        env: Arc::new(BTreeMap::<String, String>::new()),
        callback_settings: BTreeMap::new(),
        tracker: TaskTracker::new(),
        shutdown: CancellationToken::new(),
    }
}

fn catalog() -> LoggerCatalog {
    LoggerCatalog::new(inputs())
}

// a FinOps exporter is a logger in name only: one build that its export job finds again by name
pub(super) fn assert_named_base_logger(name: &str) {
    let catalog = catalog();
    let logger = catalog
        .resolve_logger(name)
        .expect("the name is available")
        .expect("the factory builds a logger");
    assert_eq!(logger.callback_name(), name);
    let existing = catalog.existing(name).expect("the export job finds it");
    assert!(Arc::ptr_eq(&logger, &existing));
    assert!(!logger.reads_call_details());
    assert!(logger.cold_storage_target().is_none());
}

fn counting_catalog(builds: &Arc<AtomicUsize>) -> LoggerCatalog {
    let counter = Arc::clone(builds);
    LoggerCatalog {
        inputs: inputs(),
        runtime: None,
        build: Arc::new(
            move |callback: CallbackName,
                  _inputs: &CatalogInputs,
                  _runtime: Option<&LoggerRuntime>,
                  _shared: &SharedOtel,
                  _in_memory: &mut Vec<Arc<dyn CallbackLogger>>| {
                counter.fetch_add(1, Ordering::SeqCst);
                let logger: Arc<dyn CallbackLogger> = Arc::new(BaseLogger {
                    name: callback.as_str().to_owned(),
                });
                Ok(logger)
            },
        ),
        built: Mutex::new(BTreeMap::new()),
        in_memory: Mutex::new(Vec::new()),
        shared: Mutex::new(None),
    }
}

fn flags() -> FeatureFlags {
    FeatureFlags {
        otel_v2_enabled: false,
    }
}

fn failing_builder(
    _callback: CallbackName,
    _inputs: &CatalogInputs,
) -> Result<Arc<dyn CallbackLogger>, CatalogError> {
    Err(CatalogError::Init {
        message: "arize needs ARIZE_API_KEY".to_owned(),
    })
}

#[rstest]
#[case::unknown_name("not_a_callback")]
#[case::stub_name("langfuse")]
fn an_unknown_or_unbuilt_name_fails_naming_the_callback(#[case] name: &str) {
    assert!(matches!(
        catalog().resolve_logger(name),
        Err(RegistryError::UnavailableAdapter { name: rejected }) if rejected == name
    ));
}

#[rstest]
#[case::prometheus("prometheus")]
#[case::datadog("datadog")]
#[case::litellm_agent("litellm_agent")]
#[case::generic_api("generic_api")]
#[case::sample_callback("sample_callback")]
#[case::rubrik("rubrik")]
#[case::sumologic("sumologic")]
#[case::qualifire_eval("qualifire_eval")]
#[case::ramp("ramp")]
#[case::dynamic_rate_limiter("dynamic_rate_limiter")]
#[case::dynamic_rate_limiter_v3("dynamic_rate_limiter_v3")]
#[case::anthropic_cache_control_hook("anthropic_cache_control_hook")]
#[case::vector_store_pre_call_hook("vector_store_pre_call_hook")]
#[case::compression_interception("compression_interception")]
fn a_server_or_hook_name_is_refused(#[case] name: &str) {
    assert!(matches!(
        catalog().resolve_logger(name),
        Err(RegistryError::UnavailableAdapter { name: rejected }) if rejected == name
    ));
}

#[rstest]
#[case::pagerduty("pagerduty")]
#[case::resend_email("resend_email")]
#[case::sendgrid_email("sendgrid_email")]
#[case::smtp_email("smtp_email")]
fn an_enterprise_factory_name_builds_a_base_logger(#[case] name: &str) {
    let logger = catalog()
        .resolve_logger(name)
        .expect("the name is available")
        .expect("the factory builds a logger");
    assert_eq!(logger.callback_name(), name);
}

#[derive(Default)]
pub(super) struct PrivacyReads(pub(super) AtomicUsize);

impl PrivacySource for PrivacyReads {
    fn current(&self) -> Settings {
        Settings {
            turn_off_message_logging: self.0.fetch_add(1, Ordering::SeqCst) == 0,
            redact_user_api_key_info: false,
        }
    }
}

#[test]
fn catalog_otel_uses_live_privacy() {
    let reads = Arc::new(PrivacyReads::default());
    let catalog = LoggerCatalog::new(CatalogSources {
        inputs: catalog_inputs("", &[("OTEL_EXPORTER", "in_memory")]),
        privacy: Arc::<PrivacyReads>::clone(&reads),
    });
    let logger = catalog.resolve_logger("otel").unwrap().unwrap();
    assert_eq!(reads.0.load(Ordering::SeqCst), 0);
    let request = event(payload_with_messages(
        r#"[{"role":"user","content":"live prompt"}]"#,
    ));
    logger.log_failure_event(&request).unwrap();
    assert_eq!(reads.0.load(Ordering::SeqCst), 1);
    logger.log_success_event(&request).unwrap();
    assert_eq!(reads.0.load(Ordering::SeqCst), 2);
    let spans = catalog
        .shared()
        .shared_exporter
        .get_finished_spans()
        .unwrap();
    assert_eq!(spans.len(), 3);
    assert!(!format!("{:?}", spans[0].attributes).contains("live prompt"));
    assert!(format!("{:?}", spans[1].attributes).contains("live prompt"));
    assert_eq!(spans[2].name, "raw_gen_ai_request");
}

#[test]
fn bare_legacy_arms_follow_the_projected_payload() {
    let source = catalog_inputs(
        "litellm_settings:\n  turn_off_message_logging: true\n",
        &[("OTEL_EXPORTER", "in_memory")],
    );
    let shared = SharedOtel::new(&source);
    let config = OpenTelemetryConfig::from_env(&shared.env);
    let prepared = legacy::prepare(&source, &shared, config, None).unwrap();
    let logger = legacy::plain(prepared).unwrap();
    let payload = payload_with_messages(r#"[{"role":"user","content":"restored prompt"}]"#);
    logger.log_success_event(&event(payload)).unwrap();
    let spans = shared.shared_exporter.get_finished_spans().unwrap();
    assert!(format!("{:?}", spans[0].attributes).contains("restored prompt"));
}

#[rstest]
#[case::configured_off(true)]
#[case::configured_on(false)]
fn standalone_otel_uses_config(#[case] turn_off: bool) {
    let source = catalog_inputs(
        &format!("litellm_settings:\n  turn_off_message_logging: {turn_off}\n"),
        &[("OTEL_EXPORTER", "in_memory")],
    );
    let shared = SharedOtel::new(&source);
    let logger = otel::build(&source, None, &shared, &mut Vec::new()).unwrap();
    let mut payload = payload_with_messages(r#"[{"role":"user","content":"private prompt"}]"#);
    payload.response = Some(
        serde_json::from_str(
            r#"{"choices":[{"message":{"role":"assistant","content":"private reply"}}]}"#,
        )
        .unwrap(),
    );
    logger.log_success_event(&event(payload)).unwrap();
    let spans = shared.shared_exporter.get_finished_spans().unwrap();
    assert_eq!(spans.len(), if turn_off { 1 } else { 2 });
    assert_eq!(spans[0].name, "litellm_request");
    let attributes = format!("{:?}", spans[0].attributes);
    assert_eq!(attributes.contains("private prompt"), !turn_off);
    assert_eq!(attributes.contains("private reply"), !turn_off);
    assert_eq!(
        spans.iter().any(|span| span.name == "raw_gen_ai_request"),
        !turn_off
    );
}

#[test]
fn logfire_uses_projected_payload() {
    // Both unnamed callbacks can send to the same collector with identical provider settings.
    let source = catalog_inputs(
        "litellm_settings:\n  turn_off_message_logging: true\n",
        &[
            ("OTEL_EXPORTER", "otlp_http"),
            ("OTEL_ENDPOINT", "https://collector.example/v1/traces"),
            ("OTEL_HEADERS", "Authorization=logfire-token"),
            ("LOGFIRE_BASE_URL", "https://collector.example"),
            ("LOGFIRE_TOKEN", "logfire-token"),
        ],
    );
    let shared = SharedOtel::new(&source);
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(shared.shared_exporter.clone())
        .build();
    shared.globals.tracer.publish(&provider);
    let mut loggers = Vec::new();
    let generic = otel::build(&source, None, &shared, &mut loggers).unwrap();
    let vendor = logfire::build(&source, None, &shared, &mut loggers).unwrap();
    let request = event(payload_with_messages(
        r#"[{"role":"user","content":"restored prompt"}]"#,
    ));
    generic.log_success_event(&request).unwrap();
    vendor.log_success_event(&request).unwrap();
    let spans = shared.shared_exporter.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 3);
    assert!(!format!("{:?}", spans[0].attributes).contains("restored prompt"));
    assert!(format!("{:?}", spans[1].attributes).contains("restored prompt"));
    assert_eq!(spans[2].name, "raw_gen_ai_request");
}

#[test]
fn a_logger_is_built_once_and_reused() {
    let builds = Arc::new(AtomicUsize::new(0));
    let catalog = counting_catalog(&builds);
    assert!(catalog.existing("pagerduty").is_none());
    let first = catalog
        .resolve_logger("pagerduty")
        .expect("the name is available")
        .expect("the factory builds a logger");
    let second = catalog
        .resolve_logger("pagerduty")
        .expect("the name is available")
        .expect("the second resolve reuses it");
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    let existing = catalog.existing("pagerduty").expect("the logger is stored");
    assert!(Arc::ptr_eq(&first, &existing));
    assert!(catalog.existing("langsmith").is_none());
}

#[test]
fn storing_a_second_logger_for_a_name_keeps_the_first() {
    let catalog = catalog();
    let first: Arc<dyn CallbackLogger> = Arc::new(BaseLogger {
        name: "first".to_owned(),
    });
    let second: Arc<dyn CallbackLogger> = Arc::new(BaseLogger {
        name: "second".to_owned(),
    });
    let stored_first = catalog.store(CallbackName::Pagerduty, Arc::clone(&first));
    let stored_second = catalog.store(CallbackName::Pagerduty, Arc::clone(&second));
    assert!(Arc::ptr_eq(&stored_first, &first));
    assert!(Arc::ptr_eq(&stored_second, &first));
}

#[test]
fn an_init_error_gives_none_and_logs_once() {
    let catalog = catalog();
    let (result, log) = logged(|| {
        let built = failing_builder(CallbackName::Arize, &catalog.inputs);
        catalog.resolve_built(CallbackName::Arize, built)
    });
    assert!(
        result
            .expect("an init error is not a resolve error")
            .is_none()
    );
    let line = log
        .lines()
        .find(|line| line.contains("Non-Blocking Error"))
        .expect("the init error is logged");
    assert!(line.contains("ERROR"));
    assert!(line.contains(
        "[Non-Blocking Error] Error initializing custom logger: arize needs ARIZE_API_KEY"
    ));
    assert_eq!(
        log.matches("[Non-Blocking Error] Error initializing custom logger")
            .count(),
        1
    );
}

#[test]
fn every_built_logger_is_listed_in_memory_in_build_order() {
    let catalog = catalog();
    assert!(catalog.in_memory_loggers().is_empty());
    catalog.resolve_logger("pagerduty").expect("available");
    catalog.resolve_logger("smtp_email").expect("available");
    let loggers = catalog.in_memory_loggers();
    let names: Vec<&str> = loggers
        .iter()
        .map(|logger| logger.callback_name())
        .collect();
    assert_eq!(names, ["pagerduty", "smtp_email"]);
    catalog.resolve_logger("pagerduty").expect("reused");
    assert_eq!(catalog.in_memory_loggers().len(), 2);
}

#[test]
fn the_logger_resolver_ignores_request_params() {
    let catalog = catalog();
    let resolver: &dyn LoggerResolver = &catalog;
    let params = BTreeMap::from([("dd_api_key".to_owned(), "secret".to_owned())]);
    let logger = resolver
        .resolve("pagerduty", &params)
        .expect("the name is available")
        .expect("the factory builds a logger");
    assert_eq!(logger.callback_name(), "pagerduty");
}

#[test]
fn a_registry_registers_the_catalog_logger_for_success() {
    let resolver: Arc<dyn LoggerResolver> = Arc::new(catalog());
    let mut registry = CallbackRegistry::new(100).with_resolver(resolver);
    assert_eq!(
        registry
            .register_configured(
                "pagerduty",
                &CallbackVars::new(),
                CallbackList::Success,
                flags()
            )
            .expect("pagerduty is available"),
        Registration::Registered
    );
    let loggers = registry.loggers(CallbackPhase::Success);
    assert_eq!(loggers.len(), 1);
    assert_eq!(
        loggers.first().expect("one logger").callback_name(),
        "pagerduty"
    );
}

#[test]
fn a_registry_with_the_catalog_refuses_an_unbuilt_name() {
    let resolver: Arc<dyn LoggerResolver> = Arc::new(catalog());
    let mut registry = CallbackRegistry::new(100).with_resolver(resolver);
    assert!(matches!(
        registry.register_configured(
            "langfuse",
            &CallbackVars::new(),
            CallbackList::Success,
            flags()
        ),
        Err(RegistryError::UnavailableAdapter { name }) if name == "langfuse"
    ));
    assert!(registry.list_identities(CallbackList::Success).is_empty());
    assert!(registry.loggers(CallbackPhase::Success).is_empty());
}
