#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::addr_eq;
use std::sync::Arc;
use std::time::Duration;

use crate::app::callbacks::telemetry::spend_loggers;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_config::loader::{ConfigLoader, EnvironmentLookup};
use betterlite_config::sections::sensitive_data_routing::Settings as SensitiveRoutingSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::callback_logger::resolver::LoggerResolver as _;
use betterlite_logging::clickhouse::clickhouse_logging::context::LensAnalysis;
use betterlite_logging::dynamic_callbacks::resolve::resolve_callback_string;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_privacy::PrivacySource;
use betterlite_logging::logging_privacy::callbacks::TrustedCallbacks;
use betterlite_logging::otel::legacy_exporters::tracer_cache::MAX_DYNAMIC_TRACER_PROVIDERS;
use betterlite_logging::otel_provider_assembly::legacy_otel_init::{
    InjectedProviders, LegacyOtelEnvironment, LegacyOtelInit, MetadataKeyOverrides,
    init_legacy_otel,
};
use betterlite_logging::otel_provider_assembly::opentelemetry_legacy_provider::GlobalProviders;
use betterlite_logging::payload::redaction::redact_standard_payload;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::catalog::CatalogInputs;
use betterlite_logging::registry::catalog::otel::{legacy, shared::SharedOtel};
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;
use tokio::task::yield_now;
use tokio::time::{advance, timeout};

use tokio_util::sync::CancellationToken;

use super::Slot;
use crate::proxy_logging::adapters::builtin::{BuiltinHookInputs, builtin_hooks};
use crate::proxy_logging::adapters::limiter::loggers::logger_identity;
use crate::proxy_logging::adapters::prompt_cache::prompt_cache_hook;
use crate::proxy_logging::adapters::skills::skills_hook;
use crate::proxy_logging::session_hooks::{SessionHookInputs, session_hooks};
use crate::proxy_logging::startup::register_callback_loggers;
use crate::proxy_logging::testing;
use crate::proxy_router::handle::RouterHandle;
use crate::routes::tests::state_for;
use crate::routing::routing_baselines::AutoRouterBaselineCache;
use crate::server::chat_setup::chat_executor;
use crate::server::logging_start::live_privacy;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::shared::Shared;

mod pointfive_delivery;

const PAYLOAD: &str = r#"{"id":"chatcmpl-1","trace_id":"trace-1","session_id":"session-1","call_type":"completion","response_cost":0.5,"status":"success","status_fields":{"llm_api_status":"success","guardrail_status":"not_run"},"total_tokens":5,"prompt_tokens":2,"completion_tokens":3,"startTime":1704067200.0,"endTime":1704067201.5,"completionStartTime":1704067200.5,"response_time":1.0,"model_map_information":{},"model":"gpt-4o","api_base":"https://api.openai.com","metadata":{},"saved_cache_cost":0.0,"request_tags":["team-a"],"model_parameters":{},"hidden_params":{},"end_user":"user-1","cache_hit":false,"response":{"id":"chatcmpl-resp","usage":{"total_tokens":5}}}"#;
const MISSING_HEADERS: &str = "callback_settings:\n  my_webhook:\n    callback_type: generic_api\n    endpoint: https://hook\n";
const POINTFIVE: &str = "litellm_settings:\n  callbacks:\n    - pointfive\n  pointfive_params:\n    api_url: http://127.0.0.1:9\n";
const ZEROBUS: &str = "litellm_settings:\n  callbacks:\n    - zerobus\ncallback_settings:\n  zerobus:\n    server_endpoint: \"https://1234567890123456.zerobus.us-west-2.cloud.databricks.com\"\n    workspace_url: \"https://dbc-1a2b3c4d.cloud.databricks.com\"\n    client_id: sp-client-id\n    table_name: main.litellm.traces\n";

fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

fn shared_with(source: &str, environment: &[(&str, &str)]) -> (Config, Shared) {
    let loaded = config(source);
    let executor = chat_executor(&loaded, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let variables = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let values = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        variables,
    )
    .unwrap();
    (loaded, values)
}

fn slot_with(source: &str, environment: &[(&str, &str)]) -> Slot {
    let (loaded, values) = shared_with(source, environment);
    Slot::new(&loaded, &values)
}

fn resolve(slot: &Slot, name: &str) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
    slot.resolver().resolve(name, &BTreeMap::new())
}

fn unavailable_name(answer: Result<Option<Arc<dyn CallbackLogger>>, RegistryError>) -> String {
    match answer {
        Err(RegistryError::UnavailableAdapter { name }) => name,
        Err(RegistryError::Validation { source }) => panic!("validation failed: {source}"),
        Ok(logger) => panic!(
            "expected an unavailable adapter, got {:?}",
            logger.is_some()
        ),
    }
}

#[tokio::test]
async fn trace_factory_reads_live_privacy() {
    let (loaded, values) = shared_with(
        "litellm_settings:\n  turn_off_message_logging: true\n",
        &[("CLICKHOUSE_URL", "http://localhost:8123")],
    );
    let loggers = spend_loggers(&loaded, &values, LensAnalysis::default()).unwrap();
    assert!(loggers.privacy.current().turn_off_message_logging);
    let overrides = &values.config_sync.runtime_overrides;
    overrides.set("turn_off_message_logging", JsonValue::Bool(false));
    assert!(!loggers.privacy.current().turn_off_message_logging);
    overrides.set("turn_off_message_logging", JsonValue::Bool(true));
    assert!(loggers.privacy.current().turn_off_message_logging);
}

fn payload_driven_logger(
    loaded: &Config,
    values: &Shared,
    exporter: &InMemorySpanExporter,
) -> Arc<dyn CallbackLogger> {
    let inputs = CatalogInputs {
        config: Arc::new(loaded.clone()),
        http: values.http.clone(),
        env: Arc::new(values.environment.clone()),
        callback_settings: loaded.sections.callback_settings.callback_settings.clone(),
        tracker: values.http.tracker.clone(),
        shutdown: CancellationToken::new(),
        aws: Arc::new(values.aws_credentials.clone()),
    };
    let otel = SharedOtel::new(&inputs);
    let environment = LegacyOtelEnvironment {
        env: &values.environment,
        clients: otel.clients(&inputs).unwrap(),
        shared_exporter: exporter.clone(),
        globals: &GlobalProviders::default(),
        proxy: None,
    };
    let init = LegacyOtelInit {
        config: None,
        callback_name: Some("langfuse_otel".to_owned()),
        overrides: MetadataKeyOverrides::default(),
        injected: InjectedProviders::default(),
        max_dynamic_tracer_providers: MAX_DYNAMIC_TRACER_PROVIDERS,
    };
    let initialized = init_legacy_otel(init, &environment).unwrap();
    legacy::complete(&inputs, &otel, initialized).unwrap()
}

fn projected_event(id: &str, privacy: &dyn PrivacySource) -> LoggerEvent {
    let mut payload: StandardLoggingPayload = serde_json::from_str(PAYLOAD).unwrap();
    id.clone_into(&mut payload.id);
    payload.messages =
        Some(serde_json::from_str(r#"[{"role":"user","content":"original prompt"}]"#).unwrap());
    if privacy.current().turn_off_message_logging {
        payload = redact_standard_payload(&payload);
    }
    LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Null),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    }
}

#[tokio::test]
async fn stored_false_restores_payload_content() {
    let (loaded, values) = shared_with(
        "litellm_settings:\n  turn_off_message_logging: true\n",
        &[("OTEL_EXPORTER", "in_memory")],
    );
    let privacy = live_privacy(&loaded, &values);
    let exporter = InMemorySpanExporter::default();
    let logger = payload_driven_logger(&loaded, &values, &exporter);
    logger
        .log_success_event(&projected_event("initial", privacy.as_ref()))
        .unwrap();
    values
        .config_sync
        .runtime_overrides
        .set("turn_off_message_logging", JsonValue::Bool(false));
    logger
        .log_success_event(&projected_event("updated", privacy.as_ref()))
        .unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    let primary: Vec<_> = spans
        .iter()
        .filter(|span| span.name == "litellm_request")
        .collect();
    assert_eq!(primary.len(), 2);
    let initial = format!("{:?}", primary[0].attributes);
    assert!(!initial.contains("original prompt"));
    assert!(initial.contains("redacted-by-litellm"));
    assert!(format!("{:?}", primary[1].attributes).contains("original prompt"));
}

#[tokio::test]
async fn prometheus_resolves_to_the_same_logger_twice() {
    let slot = slot_with("", &[]);
    let first = slot
        .resolve("prometheus", &BTreeMap::new())
        .unwrap()
        .unwrap();
    let again = resolve(&slot, "prometheus").unwrap().unwrap();
    assert_eq!(first.callback_name(), "PrometheusLogger");
    assert!(first.failure_counter().is_some());
    assert!(addr_eq(Arc::as_ptr(&first), Arc::as_ptr(&again)));
}

#[tokio::test]
async fn litellm_agent_resolves_to_a_logger_whose_events_do_nothing() {
    let slot = slot_with("", &[]);
    let agent = resolve(&slot, "litellm_agent").unwrap().unwrap();
    let again = resolve(&slot, "litellm_agent").unwrap().unwrap();
    assert_eq!(agent.callback_name(), "litellm_agent");
    assert!(addr_eq(Arc::as_ptr(&agent), Arc::as_ptr(&again)));
    assert!(agent.failure_counter().is_none());
    assert!(agent.cold_storage_target().is_none());
    assert!(!agent.reads_call_details());
    let payload: StandardLoggingPayload = serde_json::from_str(PAYLOAD).unwrap();
    let event = LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    };
    agent.log_success_event(&event).unwrap();
    agent.log_failure_event(&event).unwrap();
    agent.log_stream_event(&event).unwrap();
    let shared_event = Arc::new(event);
    agent
        .async_log_success_event(Arc::clone(&shared_event))
        .await
        .unwrap();
    agent
        .async_log_failure_event(Arc::clone(&shared_event))
        .await
        .unwrap();
    agent.async_log_stream_event(shared_event).await.unwrap();
    assert!(slot.existing("litellm_agent").is_none());
}

#[tokio::test]
async fn pagerduty_comes_from_the_catalog() {
    let slot = slot_with("", &[]);
    assert!(slot.existing("pagerduty").is_none());
    let logger = resolve(&slot, "pagerduty").unwrap().unwrap();
    assert_eq!(logger.callback_name(), "pagerduty");
    let built = slot.existing("pagerduty").unwrap();
    assert!(addr_eq(Arc::as_ptr(&logger), Arc::as_ptr(&built)));
    let listed = slot.catalog.in_memory_loggers();
    assert!(
        listed
            .iter()
            .any(|held| addr_eq(Arc::as_ptr(held), Arc::as_ptr(&logger)))
    );
}

#[tokio::test]
async fn langsmith_comes_from_the_catalog() {
    let slot = slot_with("", &[]);
    let logger = resolve(&slot, "langsmith").unwrap().unwrap();
    assert_eq!(logger.callback_name(), "langsmith");
}

// the init read blocks a worker through block_in_place, so the slot resolves zerobus on a multi-thread runtime
#[tokio::test(flavor = "multi_thread")]
async fn callback_loggers_resolve_zerobus_with_the_live_secrets() {
    let (loaded, values) = shared_with(ZEROBUS, &[]);
    values.live_secrets.environment.lock().await.insert(
        "ZEROBUS_CLIENT_SECRET".to_owned(),
        "sp-client-secret".to_owned(),
    );
    let slot = Slot::new(&loaded, &values);
    let logger = resolve(&slot, "zerobus").unwrap().unwrap();
    assert_eq!(logger.callback_name(), "zerobus");
    let built = slot.existing("zerobus").unwrap();
    assert!(addr_eq(Arc::as_ptr(&logger), Arc::as_ptr(&built)));
}

// the arm's init check blocks a worker through the catalog's runtime seam, as zerobus's does
#[tokio::test(flavor = "multi_thread")]
async fn callback_loggers_resolve_pointfive_with_the_live_secrets() {
    let (loaded, values) = shared_with(POINTFIVE, &[]);
    assert!(!values.environment.contains_key("POINTFIVE_API_KEY"));
    values
        .live_secrets
        .environment
        .lock()
        .await
        .insert("POINTFIVE_API_KEY".to_owned(), "pf-live-key".to_owned());
    let slot = Slot::new(&loaded, &values);
    let logger = resolve(&slot, "pointfive").unwrap().unwrap();
    assert_eq!(logger.callback_name(), "pointfive");
    let built = slot.existing("pointfive").unwrap();
    assert!(addr_eq(Arc::as_ptr(&logger), Arc::as_ptr(&built)));
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_loggers_refuse_pointfive_without_a_key() {
    let slot = slot_with(POINTFIVE, &[]);
    assert!(resolve(&slot, "pointfive").unwrap().is_none());
    assert!(slot.existing("pointfive").is_none());
}

#[tokio::test]
async fn catalog_initialization_failure_leaves_the_callback_unbuilt() {
    let slot = slot_with("", &[("LANGSMITH_BATCH_SIZE", "invalid")]);
    assert!(resolve(&slot, "langsmith").unwrap().is_none());
    assert!(slot.existing("langsmith").is_none());
}

#[tokio::test(start_paused = true)]
async fn catalog_flush_tasks_stop_on_shared_shutdown() {
    let state = state_for(&config(""));
    let tracker = &state.shared.http.tracker;
    let logger = resolve(&state.callback_loggers, "langsmith")
        .unwrap()
        .unwrap();
    assert_eq!(logger.callback_name(), "langsmith");
    yield_now().await;
    advance(Duration::from_secs(1)).await;
    yield_now().await;
    assert!(!tracker.is_empty());
    state.shared.shutdown.start_shutdown();
    tracker.close();
    timeout(Duration::from_secs(1), tracker.wait())
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn dropping_a_slot_also_stops_flush_tasks() {
    let state = state_for(&config(""));
    let tracker = state.shared.http.tracker.clone();
    let logger = resolve(&state.callback_loggers, "langsmith")
        .unwrap()
        .unwrap();
    yield_now().await;
    drop(state);
    tracker.close();
    timeout(Duration::from_secs(1), tracker.wait())
        .await
        .unwrap();
    assert_eq!(logger.callback_name(), "langsmith");
}

#[rstest]
#[case::datadog("datadog", "dd_api_key", &[("DD_SITE", "datadoghq.com")])]
#[case::newrelic("newrelic", "newrelic_api_key", &[])]
#[tokio::test]
async fn team_credentials_choose_separate_cached_loggers(
    #[case] name: &str,
    #[case] key: &str,
    #[case] environment: &[(&str, &str)],
) {
    let slot = slot_with("", environment);
    let team = BTreeMap::from([(key.to_owned(), "team-key".to_owned())]);
    let other = BTreeMap::from([(key.to_owned(), "another-key".to_owned())]);
    let first = slot.resolve(name, &team).unwrap().unwrap();
    let again = slot.resolver().resolve(name, &team).unwrap().unwrap();
    let second = slot.resolve(name, &other).unwrap().unwrap();
    assert_eq!(first.callback_name(), name);
    assert!(Arc::ptr_eq(&first, &again));
    assert!(!Arc::ptr_eq(&first, &second));
    assert!(slot.existing(name).is_none());
}

#[tokio::test]
async fn team_metrics_leave_the_global_newrelic_trace_logger_available() {
    let slot = slot_with("", &[]);
    let trusted = TrustedCallbacks {
        values: IndexMap::from([(
            "newrelic_api_key".to_owned(),
            SecretString::from("team-key"),
        )]),
    };
    let selected = resolve_callback_string("newrelic", &trusted, &slot).unwrap();
    let [metrics, trace] = selected.as_slice() else {
        panic!("a team key should select metrics and tracing");
    };
    assert!(!Arc::ptr_eq(metrics, trace));
    assert!(Arc::ptr_eq(trace, &slot.existing("newrelic").unwrap()));
}

#[tokio::test]
async fn newrelic_without_a_team_key_reaches_the_catalog() {
    let slot = slot_with("", &[]);
    let logger = resolve(&slot, "newrelic").unwrap().unwrap();
    assert_eq!(logger.callback_name(), "newrelic");
    let built = slot.existing("newrelic").unwrap();
    assert!(addr_eq(Arc::as_ptr(&logger), Arc::as_ptr(&built)));
}

#[tokio::test]
async fn newrelic_shares_v2_runtime() {
    let slot = slot_with("", &[("LITELLM_OTEL_V2", "true")]);
    let callback = resolve(&slot, "newrelic").unwrap().unwrap();
    let runtime = slot.runtime.as_ref().unwrap().as_ref().unwrap();
    assert!(runtime.v2_enabled);
    let built = runtime.loggers.lock().unwrap();
    assert!(
        built
            .iter()
            .any(|logger| Arc::ptr_eq(&logger.callback, &callback))
    );
}

#[rstest]
#[case::bare_generic_api("", "generic_api")]
#[case::missing_headers(MISSING_HEADERS, "my_webhook")]
#[case::missing_endpoint(
    "callback_settings:\n  custom:\n    callback_type: generic_api\n    headers: {}\n",
    "custom"
)]
#[case::init_error(
    "callback_settings:\n  pagerduty:\n    callback_type: generic_api\n    endpoint: https://hook\n    headers: {}\n    log_format: invalid\n",
    "pagerduty"
)]
#[case::compatible_without_its_variables("", "rubrik")]
#[case::datadog_without_credentials("", "datadog")]
#[case::websearch_interception("", "websearch_interception")]
#[case::code_interpreter_interception("", "code_interpreter_interception")]
#[case::dynamic_rate_limiter("", "dynamic_rate_limiter")]
#[case::anthropic_cache_control_hook("", "anthropic_cache_control_hook")]
#[case::vector_store_pre_call_hook("", "vector_store_pre_call_hook")]
#[case::compression_interception("", "compression_interception")]
#[case::azure_content_safety("", "azure_content_safety")]
#[case::lakera_prompt_injection("", "lakera_prompt_injection")]
#[case::aporia_prompt_injection("", "aporia_prompt_injection")]
#[tokio::test]
async fn names_that_build_no_logger_give_none(#[case] source: &str, #[case] name: &str) {
    let slot = slot_with(source, &[]);
    assert!(resolve(&slot, name).unwrap().is_none());
    assert!(slot.existing(name).is_none());
}

#[tokio::test]
async fn a_complete_generic_api_entry_resolves_before_the_catalog() {
    let source = "callback_settings:\n  pagerduty:\n    callback_type: generic_api\n    endpoint: https://hook\n    headers:\n      Authorization: Bearer sk-hook\n";
    let slot = slot_with(source, &[]);
    let logger = resolve(&slot, "pagerduty").unwrap().unwrap();
    assert!(slot.existing("pagerduty").is_none());
    assert_eq!(logger.callback_name(), "generic_api");
    let underlying = slot.catalog.resolve_logger("pagerduty").unwrap().unwrap();
    assert_eq!(underlying.callback_name(), "pagerduty");
    assert!(slot.existing("pagerduty").is_none());
}

#[rstest]
#[case::missing_headers("endpoint: https://hook")]
#[case::missing_endpoint("headers: {}")]
#[tokio::test]
async fn an_incomplete_entry_named_after_a_catalog_logger_reaches_the_catalog(#[case] field: &str) {
    let source =
        format!("callback_settings:\n  pagerduty:\n    callback_type: generic_api\n    {field}\n");
    let slot = slot_with(&source, &[]);
    let logger = resolve(&slot, "pagerduty").unwrap().unwrap();
    assert_eq!(logger.callback_name(), "pagerduty");
}

#[tokio::test]
async fn an_unknown_name_is_an_unavailable_adapter_naming_it() {
    let slot = slot_with("", &[]);
    assert_eq!(
        unavailable_name(resolve(&slot, "not_a_logger")),
        "not_a_logger"
    );
}

#[tokio::test]
async fn an_uninstalled_catalog_arm_preserves_its_name() {
    let slot = slot_with("", &[]);
    assert_eq!(unavailable_name(resolve(&slot, "wandb")), "wandb");
}

fn builtin_inputs(state: &Arc<ServerState>) -> BuiltinHookInputs {
    let usage_cache = state.shared.proxy_logging.internal_usage_cache();
    let router = Arc::new(RouterHandle::default());
    let agents = Arc::new(AgentRegistry::default());
    let environment: Arc<dyn EnvironmentLookup> = Arc::new(BTreeMap::<String, String>::new());
    let sessions = session_hooks(SessionHookInputs {
        usage_cache: Arc::clone(&usage_cache),
        router: Arc::clone(&router),
        agents: Arc::clone(&agents),
        environment: Arc::clone(&environment),
        sensitive_data_routing: SensitiveRoutingSettings::default(),
    });
    BuiltinHookInputs {
        prompt_cache_hook: prompt_cache_hook(Arc::clone(&usage_cache)),
        autorouter_baseline_cache: AutoRouterBaselineCache(Arc::clone(&usage_cache)),
        usage_cache,
        router,
        agents,
        environment,
        session_hooks: sessions,
        skills_hook: skills_hook(state),
    }
}

#[tokio::test]
async fn callback_loggers_fill_the_success_registry() {
    let loaded = config("litellm_settings:\n  callbacks: [prometheus]\n");
    let state = state_for(&loaded);
    let settings = &loaded.sections.callback_settings;
    let mut registry = CallbackRegistry::new(settings.max_callbacks)
        .with_resolver(state.callback_loggers.resolver());
    register_callback_loggers(&mut registry, settings).unwrap();
    let [configured] = registry.list_identities(CallbackList::Callbacks) else {
        panic!("only prometheus was configured");
    };
    assert_eq!(configured.class_name, "prometheus");
    assert!(registry.failure_counter().is_some());
    let harness = testing::proxy_logging_with_limiter().unwrap();
    harness.logging.register_limiter_loggers(&mut registry);
    let limited = registry.list_identities(CallbackList::Callbacks);
    let [prometheus, success, failure] = limited else {
        panic!("the limiter's two loggers follow prometheus");
    };
    assert_eq!(prometheus.class_name, "prometheus");
    assert_eq!(success, &logger_identity("success"));
    assert_eq!(failure, &logger_identity("failure"));
    harness
        .logging
        .install_builtin_hooks(builtin_hooks(builtin_inputs(&state)))
        .unwrap();
    harness.logging.register_builtin_loggers(&mut registry);
    harness.logging.register_builtin_loggers(&mut registry);
    let [first, second, third, budget, cache] = registry.list_identities(CallbackList::Callbacks)
    else {
        panic!("each builtin logger is registered once");
    };
    assert_eq!(first.class_name, "prometheus");
    assert_eq!(second, &logger_identity("success"));
    assert_eq!(third, &logger_identity("failure"));
    assert_eq!(budget.class_name, "_PROXY_MaxBudgetPerSessionHandler");
    assert_eq!(cache.class_name, "PromptCacheObserver");
}

#[tokio::test]
async fn hook_names_resolve_to_none() {
    let slot = slot_with("", &[]);
    assert!(resolve(&slot, "detect_prompt_injection").unwrap().is_none());
    assert!(resolve(&slot, "presidio").unwrap().is_none());
    assert!(slot.existing("detect_prompt_injection").is_none());
    assert!(slot.existing("presidio").is_none());
    let detect = slot.catalog.resolve_logger("detect_prompt_injection");
    assert_eq!(unavailable_name(detect), "detect_prompt_injection");
    assert_eq!(
        unavailable_name(slot.catalog.resolve_logger("presidio")),
        "presidio"
    );
}

#[test]
fn errors_before_resolution() {
    let environment = [
        ("LITELLM_OTEL_V2", "true"),
        ("OTEL_ATTRIBUTE_COUNT_LIMIT", "-1"),
    ];
    let slot = slot_with("", &environment);
    let error = slot.runtime.as_ref().err().unwrap();
    assert!(error.to_string().contains("OTEL_ATTRIBUTE_COUNT_LIMIT"));
    assert!(slot.catalog.in_memory_loggers().is_empty());
}
