#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_logging::callback_config::{CallbackVars, FeatureFlags};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::handler::{SuccessHandler, async_success_handler};
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio_util::task::TaskTracker;

use super::start_logging;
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
    let shared = shared_from_startup(&shared_chat, outputs, &TaskTracker::new(), false)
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

fn logging_state() -> LoggingState {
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
async fn start_logging_reads_the_handler_settings_from_the_config() {
    let config = loaded(CONFIG);
    let wiring = start_logging(
        &config,
        Arc::new(RwLock::new(CallbackRegistry::new(16))),
        Arc::new(ChatStreamAssembler),
    )
    .expect("the logging parts start");
    assert_eq!(
        wiring.success.excluded_fields,
        vec!["messages".to_owned(), "response".to_owned()]
    );
    assert!(wiring.success.privacy.turn_off_message_logging);
    assert!(!wiring.success.privacy.redact_user_api_key_info);
    let known = wiring.success.known_callback.as_ref();
    assert!(known("langfuse"));
    assert!(!known("my_custom_callback"));
    wiring.pipeline.stop().await;
}

#[tokio::test]
async fn registry_is_the_started_registry() {
    let outputs = StartupOutputs::in_memory().unwrap();
    let started = Arc::clone(&outputs.callbacks);
    let booted = boot("{}", outputs).await.unwrap();
    let wiring = Slot::wiring(&booted.state).unwrap();
    assert!(Arc::ptr_eq(&wiring.success.registry, &started));
    assert!(Arc::ptr_eq(&booted.state.shared.callbacks, &started));
    booted.stop().await;
}

#[tokio::test]
async fn registry_keeps_start_entries() {
    let outputs = StartupOutputs::in_memory().unwrap();
    let counter = Arc::new(SuccessCounter::default());
    let prompt = CallbackIdentity {
        class_name: PROMPT_CLASS.to_owned(),
        attributes: IndexMap::from([(
            "prompt_id".to_owned(),
            Attribute::Text("greeting".to_owned()),
        )]),
    };
    let mut registry = outputs.callbacks.write().unwrap();
    let prompt_registration =
        registry.register(prompt, CallbackSink::Tracing, CallbackList::Callbacks);
    let counter_registration =
        SuccessCounter::register(&counter, &mut registry, CallbackList::Callbacks);
    drop(registry);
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
    let booted = boot("{}", StartupOutputs::in_memory().unwrap())
        .await
        .unwrap();
    let counter = Arc::new(SuccessCounter::default());
    let mut registry = booted.state.shared.callbacks.write().unwrap();
    let registration = SuccessCounter::register(&counter, &mut registry, CallbackList::Success);
    drop(registry);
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
    let mut logging = logging_state();
    let mut correlation = CorrelationContext::default();
    async_success_handler(&handler, &mut logging, &mut correlation, &request).await;
    assert_eq!(counter.successes.load(Ordering::SeqCst), 1);
    booted.stop().await;
}

#[tokio::test]
async fn registry_resolves_after_application() {
    let booted = boot("{}", StartupOutputs::in_memory().unwrap())
        .await
        .unwrap();
    let mut registry = booted.state.shared.callbacks.write().unwrap();
    let resolved = registry.register_configured(
        "prometheus",
        &CallbackVars::new(),
        CallbackList::Callbacks,
        FLAGS,
    );
    drop(registry);
    assert!(matches!(resolved, Ok(Registration::Registered)));
    let fresh = StartupOutputs::in_memory().unwrap();
    let mut empty = fresh.callbacks.write().unwrap();
    let unresolved = empty.register_configured(
        "prometheus",
        &CallbackVars::new(),
        CallbackList::Callbacks,
        FLAGS,
    );
    drop(empty);
    assert!(matches!(
        unresolved,
        Err(RegistryError::UnavailableAdapter { name }) if name == "prometheus"
    ));
    booted.stop().await;
}

#[tokio::test]
async fn registry_starts_the_legacy_plan() {
    let booted = boot(LEGACY_PROMETHEUS, StartupOutputs::in_memory().unwrap())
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
    let booted = boot(STARTED_PROMETHEUS, StartupOutputs::in_memory().unwrap())
        .await
        .unwrap();
    let (classes, loggers) = handler_view(&booted.state);
    assert_eq!(listed(&classes, "prometheus"), 1);
    assert_eq!(listed(&loggers, PROMETHEUS_LOGGER), 1);
    booted.stop().await;
}

#[tokio::test]
async fn registry_routes_legacy_hooks() {
    let booted = boot(LEGACY_HOOK, StartupOutputs::in_memory().unwrap())
        .await
        .unwrap();
    let (classes, _loggers) = handler_view(&booted.state);
    assert_eq!(listed(&classes, "lakera_prompt_injection"), 0);
    booted.stop().await;
    let Err(error) = boot(LEGACY_INTERCEPTION, StartupOutputs::in_memory().unwrap()).await else {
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
    let booted = boot(LEGACY_UNBUILT, StartupOutputs::in_memory().unwrap())
        .await
        .unwrap();
    let (classes, _loggers) = handler_view(&booted.state);
    assert_eq!(listed(&classes, "my_webhook"), 0);
    assert_eq!(position(&classes, LIMITER), Some(0));
    booted.stop().await;
}
