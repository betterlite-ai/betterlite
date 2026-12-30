#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_logging::callback_config::{CallbackVars, FeatureFlags};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::cold_storage_key::{ColdStorageLocator, ColdStorageTarget};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::handler::{SuccessHandler, async_success_handler};
use betterlite_logging::logging_success::ports::StandardPayloadBuilder;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_logging::s3_transport::options::PartitionGranularity;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use chrono::DateTime;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::{start_logging, success_inputs};
use crate::api::anthropic_messages_routes::tests::support::logging_state;
use crate::app::tests::started_state;
use crate::proxy_logging::adapters::limiter::loggers::logger_identity;
use crate::proxy_logging::failure_ports::runtime::failure_runtime;
use crate::routes::tests::{executor_and_shared, state_for};
use crate::routing::router_observations::SUCCESS_CALLBACK_NAME;
use crate::routing::routing_budgets::logger::CALLBACK_NAME;
use crate::server::chat_setup::chat_executor;
use crate::server::inputs::StartupOutputs;
use crate::server::shared_state::shared_from_startup;
use crate::server::{ServerError, application};
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

const CONFIG: &str = r#"
model_list:
  - {model_name: g, litellm_params: {model: openai/m, api_key: k}}
litellm_settings:
  turn_off_message_logging: true
  standard_logging_payload_excluded_fields: ["messages", "response"]
  log_client_error_tracebacks: true
"#;
const COLD_STORAGE_CONFIG: &str = "litellm_settings:\n  cold_storage_custom_logger: s3_v2\n";
const ARCHIVE_CONFIG: &str = "litellm_settings:\n  cold_storage_custom_logger: s3_v2\ncallback_settings:\n  s3_v2:\n    s3_bucket_name: logs\n    s3_region_name: us-east-1\n    s3_endpoint_url: http://127.0.0.1:9000\n    s3_path: archive\n    s3_aws_access_key_id: AKIDTEST\n    s3_aws_secret_access_key: secrettest\n";
const REPLY: &str = r#"{"id": "chatcmpl-cold", "object": "chat.completion", "model": "fixture-model", "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello"}}], "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}}"#;

async fn stamped_key(source: &str) -> Option<String> {
    let state = state_for(&loaded(source));
    let wiring = start_logging(
        &state,
        Arc::new(RwLock::new(CallbackRegistry::new(16))),
        Arc::new(ChatStreamAssembler),
    )
    .expect("the logging parts start");
    let reply: Json = serde_json::from_str(REPLY).unwrap();
    let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00").unwrap();
    let end = DateTime::parse_from_rfc3339("2024-01-01T00:00:01+00:00").unwrap();
    let payload = StandardPayloadBuilder::build(
        wiring.success.payload_builder.as_ref(),
        &logging_state(),
        &reply,
        start,
        end,
    )
    .expect("the payload builds");
    wiring.pipeline.stop().await;
    payload.metadata.cold_storage_object_key
}

const LIMITER: &str = "_PROXY_VirtualKeyModelMaxBudgetLimiter";
const PROMPT_CLASS: &str = "CustomPromptManagement";
const COUNTER_NAME: &str = "success_counter";
const PROMETHEUS_LOGGER: &str = "PrometheusLogger";
const FLAGS: FeatureFlags = FeatureFlags {
    otel_v2_enabled: false,
};

const LEGACY_PROMETHEUS: &str = "litellm_settings:\n  guardrails:\n    - metrics:\n        callbacks: [prometheus]\n        default_on: true\n";
const STARTED_PROMETHEUS: &str = "litellm_settings:\n  callbacks: [prometheus]\n  guardrails:\n    - metrics:\n        callbacks: [prometheus]\n        default_on: true\n";
const LEGACY_HOOK: &str = "litellm_settings:\n  guardrails:\n    - injection:\n        callbacks: [lakera_prompt_injection]\n        default_on: true\n";
const LEGACY_INTERCEPTION: &str = "litellm_settings:\n  guardrails:\n    - search:\n        callbacks: [websearch_interception]\n        default_on: true\n";
const LEGACY_UNBUILT: &str = "litellm_settings:\n  guardrails:\n    - webhook:\n        callbacks: [my_webhook]\n        default_on: true\ncallback_settings:\n  my_webhook:\n    callback_type: generic_api\n    endpoint: https://hook\n";

// a logger that counts the success events it receives, for tests that send one through a registry
#[derive(Default)]
pub(crate) struct SuccessCounter {
    pub(crate) successes: AtomicUsize,
}

impl SuccessCounter {
    pub(crate) fn register(
        counter: &Arc<Self>,
        registry: &mut CallbackRegistry,
        list: CallbackList,
    ) -> Registration {
        let logger: Arc<dyn CallbackLogger> = Arc::<Self>::clone(counter);
        let identity = CallbackIdentity {
            class_name: COUNTER_NAME.to_owned(),
            attributes: IndexMap::new(),
        };
        registry.register(identity, CallbackSink::Logger(logger), list)
    }
}

#[async_trait]
impl CallbackLogger for SuccessCounter {
    fn callback_name(&self) -> &'static str {
        COUNTER_NAME
    }

    async fn async_log_success_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.successes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct Booted {
    state: Arc<ServerState>,
    tasks: TaskTracker,
}

impl Booted {
    async fn stop(self) {
        Slot::wiring(&self.state).unwrap().pipeline.stop().await;
        self.tasks.close();
        self.tasks.wait().await;
    }
}

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

// application() over Shared built from the given lifespan values, as B8610's inputs tests run it
async fn boot(source: &str, outputs: StartupOutputs) -> Result<Booted, ServerError> {
    let config = loaded(source);
    let shared_chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_startup(&config, &shared_chat, outputs, &TaskTracker::new(), false)
        .await
        .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let tasks = TaskTracker::new();
    let (_router, state) = application(&config, chat, shared, &tasks).await?;
    Ok(Booted { state, tasks })
}

// what the success handler reads: the class names in litellm.callbacks and the success loggers, in order
fn handler_view(state: &Arc<ServerState>) -> (Vec<String>, Vec<String>) {
    let wiring = Slot::wiring(state).unwrap();
    let registry = wiring.success.registry.read().unwrap();
    let classes = registry
        .list_identities(CallbackList::Callbacks)
        .iter()
        .map(|identity| identity.class_name.clone())
        .collect();
    let loggers = registry
        .loggers(CallbackPhase::Success)
        .iter()
        .map(|logger| logger.callback_name().to_owned())
        .collect();
    drop(registry);
    (classes, loggers)
}

fn listed(names: &[String], name: &str) -> usize {
    names.iter().filter(|entry| *entry == name).count()
}

fn position(names: &[String], name: &str) -> Option<usize> {
    names.iter().position(|entry| entry == name)
}

fn later_logging_state() -> LoggingState {
    let init: LoggingInit = serde_json::from_str(
        r#"{"model":"gpt-4o-mini","call_type":"acompletion","start_time":"2026-02-01T00:00:00+00:00","litellm_call_id":"call-later","function_id":"function-later","stream":false}"#,
    )
    .unwrap();
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    let redactor = Redactor::new(16).unwrap();
    let next_trace = || "trace-later".to_owned();
    LoggingState::new(init, setup, &redactor, next_trace, || Duration::ZERO).unwrap()
}

#[tokio::test]
async fn failure_runtime_leaves_success_pricing_uninitialized() {
    let config = loaded("");
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let reader = Arc::new(RecordingReader::default());
    shared.live_secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![PTU_COST_ATTRIBUTION_ENV_VAR.to_owned()]),
        Arc::default(),
    );
    shared.secrets = Arc::clone(&shared.live_secrets.lookup);
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    reader.reads.lock().unwrap().clear();

    failure_runtime(&state).unwrap();
    assert!(reader.reads.lock().unwrap().is_empty());
    assert!(state.chat_calls.cell.get().is_none());
    assert!(success_inputs(&state).unwrap().cost.is_none());

    let wiring = Slot::wiring(&state).unwrap();
    assert!(wiring.success.cost.is_some());
    assert!(Arc::ptr_eq(&wiring, &Slot::wiring(&state).unwrap()));
    failure_runtime(&state).unwrap();
    wiring.pipeline.stop().await;
    assert_eq!(
        *reader.reads.lock().unwrap(),
        [PTU_COST_ATTRIBUTION_ENV_VAR]
    );
}

#[tokio::test]
async fn start_logging_reads_the_handler_settings_from_the_config() {
    let state = state_for(&loaded(CONFIG));
    let wiring = start_logging(
        &state,
        Arc::new(RwLock::new(CallbackRegistry::new(16))),
        Arc::new(ChatStreamAssembler),
    )
    .expect("the logging parts start");
    assert_eq!(
        wiring.success.excluded_fields,
        vec!["messages".to_owned(), "response".to_owned()]
    );
    let privacy = wiring.success.privacy.current();
    assert!(privacy.turn_off_message_logging);
    assert!(!privacy.redact_user_api_key_info);
    let known = wiring.success.known_callback.as_ref();
    assert!(known("langfuse"));
    assert!(!known("my_custom_callback"));
    wiring.pipeline.stop().await;
}

#[tokio::test]
async fn db_override_turn_off_message_logging_payload() {
    let state = state_for(&loaded(""));
    let wiring = start_logging(
        &state,
        Arc::new(RwLock::new(CallbackRegistry::new(16))),
        Arc::new(ChatStreamAssembler),
    )
    .expect("the logging parts start");
    let handler = wiring.success.as_ref();
    assert!(
        !SuccessHandler::from(handler)
            .privacy
            .turn_off_message_logging
    );
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides.set("turn_off_message_logging", JsonValue::Bool(true));
    assert!(
        SuccessHandler::from(handler)
            .privacy
            .turn_off_message_logging,
        "the next success event redacts its messages"
    );
    overrides.set(
        "turn_off_message_logging",
        JsonValue::String("yes".to_owned()),
    );
    assert!(
        !SuccessHandler::from(handler)
            .privacy
            .turn_off_message_logging,
        "a stored value that does not parse keeps the startup flag"
    );
}

#[tokio::test]
async fn registry_is_the_started_registry() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let started = Arc::clone(&outputs.callbacks);
    let booted = boot("{}", outputs).await.unwrap();
    let wiring = Slot::wiring(&booted.state).unwrap();
    assert!(Arc::ptr_eq(&wiring.success.registry, &started));
    assert!(Arc::ptr_eq(&booted.state.shared.callbacks, &started));
    booted.stop().await;
}

#[tokio::test]
async fn registry_keeps_start_entries() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let counter = Arc::new(SuccessCounter::default());
    let prompt = CallbackIdentity {
        class_name: PROMPT_CLASS.to_owned(),
        attributes: IndexMap::from([(
            "prompt_id".to_owned(),
            Attribute::Text("greeting".to_owned()),
        )]),
    };
    let prompt_registration = outputs.callbacks.write().unwrap().register(
        prompt,
        CallbackSink::Tracing,
        CallbackList::Callbacks,
    );
    let counter_registration = SuccessCounter::register(
        &counter,
        &mut outputs.callbacks.write().unwrap(),
        CallbackList::Callbacks,
    );
    assert_eq!(prompt_registration, Registration::Registered);
    assert_eq!(counter_registration, Registration::Registered);
    let booted = boot("{}", outputs).await.unwrap();
    let (classes, loggers) = handler_view(&booted.state);
    assert_eq!(listed(&classes, PROMPT_CLASS), 1);
    assert_eq!(position(&classes, LIMITER), Some(0));
    let limiter = position(&loggers, LIMITER);
    assert!(limiter.is_some());
    assert!(limiter < position(&loggers, COUNTER_NAME));
    booted.stop().await;
}

#[tokio::test]
async fn registry_reaches_later_loggers() {
    let booted = boot("{}", StartupOutputs::in_memory(&Arc::default()).unwrap())
        .await
        .unwrap();
    let counter = Arc::new(SuccessCounter::default());
    let registration = SuccessCounter::register(
        &counter,
        &mut booted.state.shared.callbacks.write().unwrap(),
        CallbackList::Success,
    );
    assert_eq!(registration, Registration::Registered);
    let wiring = Slot::wiring(&booted.state).unwrap();
    let handler = SuccessHandler::from(wiring.success.as_ref());
    let response: Json = serde_json::from_str(
        r#"{"id":"chatcmpl-later","object":"chat.completion","model":"gpt-4o-mini","choices":[]}"#,
    )
    .unwrap();
    let request = SuccessRequest {
        result: SuccessResult::Chat(response),
        start_time: None,
        end_time: None,
        cache_hit: Some(false),
        prefer_async_handlers: true,
        standard_logging_object: None,
        guardrail_snapshot: None,
    };
    let mut logging = later_logging_state();
    let mut correlation = CorrelationContext::default();
    async_success_handler(&handler, &mut logging, &mut correlation, &request).await;
    assert_eq!(counter.successes.load(Ordering::SeqCst), 1);
    booted.stop().await;
}

#[tokio::test]
async fn registry_resolves_after_application() {
    let booted = boot("{}", StartupOutputs::in_memory(&Arc::default()).unwrap())
        .await
        .unwrap();
    let resolved = booted
        .state
        .shared
        .callbacks
        .write()
        .unwrap()
        .register_configured(
            "prometheus",
            &CallbackVars::new(),
            CallbackList::Callbacks,
            FLAGS,
        );
    assert!(matches!(resolved, Ok(Registration::Registered)));
    let fresh = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let unresolved = fresh.callbacks.write().unwrap().register_configured(
        "prometheus",
        &CallbackVars::new(),
        CallbackList::Callbacks,
        FLAGS,
    );
    assert!(matches!(
        unresolved,
        Err(RegistryError::UnavailableAdapter { name }) if name == "prometheus"
    ));
    booted.stop().await;
}

#[tokio::test]
async fn registry_starts_the_legacy_plan() {
    let booted = boot(
        LEGACY_PROMETHEUS,
        StartupOutputs::in_memory(&Arc::default()).unwrap(),
    )
    .await
    .unwrap();
    let (classes, loggers) = handler_view(&booted.state);
    assert_eq!(listed(&classes, "prometheus"), 1);
    assert_eq!(position(&classes, LIMITER), Some(0));
    assert!(position(&classes, "prometheus") > Some(0));
    assert_eq!(listed(&loggers, PROMETHEUS_LOGGER), 1);
    booted.stop().await;
}

#[tokio::test]
async fn registry_skips_a_started_legacy_name() {
    let booted = boot(
        STARTED_PROMETHEUS,
        StartupOutputs::in_memory(&Arc::default()).unwrap(),
    )
    .await
    .unwrap();
    let (classes, loggers) = handler_view(&booted.state);
    assert_eq!(listed(&classes, "prometheus"), 1);
    assert_eq!(listed(&loggers, PROMETHEUS_LOGGER), 1);
    booted.stop().await;
}

#[tokio::test]
async fn registry_routes_legacy_hooks() {
    let booted = boot(
        LEGACY_HOOK,
        StartupOutputs::in_memory(&Arc::default()).unwrap(),
    )
    .await
    .unwrap();
    let (classes, _loggers) = handler_view(&booted.state);
    assert_eq!(listed(&classes, "lakera_prompt_injection"), 0);
    booted.stop().await;
    let Err(error) = boot(
        LEGACY_INTERCEPTION,
        StartupOutputs::in_memory(&Arc::default()).unwrap(),
    )
    .await
    else {
        panic!("an SDK interception in a legacy guardrail must stop startup");
    };
    assert!(matches!(
        &error,
        ServerError::LegacyHookCallback { callback } if callback == "websearch_interception"
    ));
    assert!(error.to_string().contains("websearch_interception"));
}

#[tokio::test]
async fn registry_starts_a_legacy_name_built_as_none() {
    let booted = boot(
        LEGACY_UNBUILT,
        StartupOutputs::in_memory(&Arc::default()).unwrap(),
    )
    .await
    .unwrap();
    let (classes, _loggers) = handler_view(&booted.state);
    assert_eq!(listed(&classes, "my_webhook"), 0);
    assert_eq!(position(&classes, LIMITER), Some(0));
    booted.stop().await;
}

#[tokio::test]
async fn cold_storage_stamps_the_object_key_when_configured() {
    let key = stamped_key(COLD_STORAGE_CONFIG).await;
    assert_eq!(
        key.as_deref(),
        Some("2024-01-01/time-00-00-00-000000_chatcmpl-cold.json")
    );
}

#[tokio::test]
async fn cold_storage_stamps_nothing_without_the_setting() {
    assert_eq!(stamped_key("").await, None);
}

#[tokio::test]
async fn cold_storage_reads_the_slot_catalog() {
    let state = state_for(&loaded(ARCHIVE_CONFIG));
    let resolver = state.callback_loggers.resolver();
    let built = LoggerResolver::resolve(resolver.as_ref(), "s3_v2", &BTreeMap::new())
        .expect("the s3_v2 logger resolves");
    assert!(built.is_some());
    let inputs = success_inputs(&state).expect("the success inputs build");
    let locator = inputs
        .payload
        .sources
        .cold_storage
        .as_ref()
        .expect("the success payload has a cold storage locator");
    assert_eq!(
        ColdStorageLocator::locate(locator.as_ref()),
        Some(ColdStorageTarget {
            s3_path: "archive".to_owned(),
            partition_granularity: PartitionGranularity::Day,
        })
    );
    let tracker = state.shared.http.tracker.clone();
    state.shared.shutdown.start_shutdown();
    tracker.close();
    timeout(Duration::from_secs(1), tracker.wait())
        .await
        .expect("the flush loop stops on shutdown");
}

const BUDGETED_CALLBACKS: &str = "litellm_settings:\n  callbacks: [prometheus]\nrouter_settings:\n  provider_budget_config:\n    openai: {budget_limit: 10, time_period: 1d}\n";

#[tokio::test]
async fn registry_lists_the_budget_limiter() {
    let state = started_state(&loaded(BUDGETED_CALLBACKS)).await;
    let (classes, loggers) = handler_view(&state);
    let limiter = logger_identity("success").class_name;
    let budget = position(&classes, CALLBACK_NAME).unwrap();
    let configured = position(&classes, "prometheus").unwrap();
    let first_limiter = position(&classes, &limiter).unwrap();
    // after the configured callbacks, before the proxy hooks _add_proxy_hooks appends
    assert!(configured < budget && budget < first_limiter, "{classes:?}");
    assert_eq!(listed(&classes, CALLBACK_NAME), 1);
    assert_eq!(listed(&loggers, CALLBACK_NAME), 1);
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[tokio::test]
async fn registry_lists_the_budget_limiter_only_with_budgets() {
    let state = started_state(&loaded("litellm_settings:\n  callbacks: [prometheus]\n")).await;
    let (classes, loggers) = handler_view(&state);
    assert_eq!(listed(&classes, CALLBACK_NAME), 0);
    assert_eq!(listed(&loggers, CALLBACK_NAME), 0);
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[tokio::test]
async fn registry_lists_the_router_success_callback_once() {
    let state = started_state(&loaded(BUDGETED_CALLBACKS)).await;
    let (classes, loggers) = handler_view(&state);
    // the async success list only, so the input and failure handlers never see it
    assert_eq!(listed(&loggers, SUCCESS_CALLBACK_NAME), 1);
    assert_eq!(listed(&classes, SUCCESS_CALLBACK_NAME), 0);
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}
