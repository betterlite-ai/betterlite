use std::sync::{Arc, Mutex, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::LoggerEvent;
use crate::logging_failure::deployment::{DeploymentFailureEvent, DeploymentFailureListener};
use crate::logging_failure::handlers::async_failure_handler;
use crate::logging_failure::{FailureRecord, FailureReport};
use crate::logging_metadata::exception::ExceptionFacts;
use crate::logging_state::LoggingInit;
use crate::logging_state::correlation::CorrelationContext;
use crate::registry::CallbackRegistry;
use crate::registry::identity::CallbackIdentity;
use crate::registry::phases::CallbackList;
use crate::registry::sink::CallbackSink;

use super::support::{
    Harness, build, call, callbacks, init, params, report, run_async_handler, text,
};

// what the listener saw and when, next to the async logger that runs after it
struct Journal {
    entries: Mutex<Vec<String>>,
}

impl Journal {
    fn entries(&self) -> Vec<String> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn push(&self, entry: String) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }
}

struct RecordingListener {
    journal: Arc<Journal>,
}

#[async_trait]
impl DeploymentFailureListener for RecordingListener {
    async fn deployment_failed(&self, event: &DeploymentFailureEvent<'_>) {
        let message = event.exception.message.clone().unwrap_or_default();
        let prepared = event.state.model_call_details.get("log_event_type");
        self.journal.push(format!(
            "listener|{}|{message}|{}",
            event.state.litellm_call_id,
            prepared == Some(&Json::Text("failed_api_call".to_owned()))
        ));
    }
}

struct JournalLogger {
    journal: Arc<Journal>,
}

#[async_trait]
impl CallbackLogger for JournalLogger {
    fn callback_name(&self) -> &'static str {
        "journal"
    }

    async fn async_log_failure_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.journal.push("logger".to_owned());
        Ok(())
    }
}

fn journal() -> Arc<Journal> {
    Arc::new(Journal {
        entries: Mutex::new(Vec::new()),
    })
}

fn listening(harness: &mut Harness, journal: &Arc<Journal>) {
    let listener: Arc<dyn DeploymentFailureListener> = Arc::new(RecordingListener {
        journal: Arc::clone(journal),
    });
    harness.deployment_listeners.push(listener);
}

fn journal_registry(journal: &Arc<Journal>) -> RwLock<CallbackRegistry> {
    let mut registry = CallbackRegistry::new(10);
    let _registration = registry.register(
        CallbackIdentity {
            class_name: "journal".to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::new(JournalLogger {
            journal: Arc::clone(journal),
        })),
        CallbackList::Failure,
    );
    RwLock::new(registry)
}

fn async_init() -> LoggingInit {
    let mut logging_init = init();
    logging_init.litellm_params = params(&[("acompletion", Json::Bool(true))]);
    logging_init
}

#[tokio::test]
async fn deployment_listener_hears_the_failure_once_before_the_async_loggers() {
    let journal = journal();
    let registry = journal_registry(&journal);
    let mut harness = Harness::new();
    listening(&mut harness, &journal);
    let mut state = build(async_init());
    let mut record = FailureRecord::default();
    let mut context = CorrelationContext::default();
    run_async_handler(&mut state, &mut record, &mut context, &registry, &harness).await;
    assert_eq!(
        journal.entries(),
        [
            "listener|call-1|provider exploded|true".to_owned(),
            "logger".to_owned()
        ]
    );
}

#[tokio::test]
async fn deployment_listener_hears_a_second_dispatch_on_the_same_state_no_more() {
    let journal = journal();
    let registry = journal_registry(&journal);
    let mut harness = Harness::new();
    listening(&mut harness, &journal);
    let mut state = build(async_init());
    let mut record = FailureRecord::default();
    let mut context = CorrelationContext::default();
    run_async_handler(&mut state, &mut record, &mut context, &registry, &harness).await;
    run_async_handler(&mut state, &mut record, &mut context, &registry, &harness).await;
    let heard = journal
        .entries()
        .into_iter()
        .filter(|entry| entry.starts_with("listener"))
        .count();
    assert_eq!(heard, 1);
}

// failure_handler_helper_fn could not build the payload's details, so neither LiteLLM's callbacks nor the listener run
#[tokio::test]
async fn deployment_listener_never_hears_a_dispatch_whose_payload_cannot_be_built() {
    let journal = journal();
    let registry = journal_registry(&journal);
    let mut harness = Harness::new();
    listening(&mut harness, &journal);
    let mut logging_init = async_init();
    logging_init
        .litellm_params
        .insert("metadata".to_owned(), text("not a mapping"));
    let mut state = build(logging_init);
    let mut record = FailureRecord::default();
    let mut context = CorrelationContext::default();
    let exception: ExceptionFacts = serde_json::from_str(
        r#"{"class_name": "RateLimitError", "message": "slow down", "headers": {"retry-after": "30"}}"#,
    )
    .unwrap();
    let failure = FailureReport {
        exception: Arc::new(exception),
        traceback: String::new(),
        start_time: None,
        end_time: None,
    };
    async_failure_handler(
        &mut call(&mut state, &mut record, &mut context),
        &failure,
        &callbacks(&registry),
        &harness.deps(),
    )
    .await;
    assert!(journal.entries().is_empty());
}

// LiteLLM's callable failure callbacks run even when build_standard_logging_payload answered None
#[tokio::test]
async fn deployment_listener_hears_a_dispatch_without_a_standard_payload() {
    let journal = journal();
    let registry = journal_registry(&journal);
    let mut harness = Harness::without_payload();
    listening(&mut harness, &journal);
    let mut state = build(async_init());
    let mut record = FailureRecord::default();
    let mut context = CorrelationContext::default();
    async_failure_handler(
        &mut call(&mut state, &mut record, &mut context),
        &report("provider exploded"),
        &callbacks(&registry),
        &harness.deps(),
    )
    .await;
    assert_eq!(
        journal.entries(),
        ["listener|call-1|provider exploded|true".to_owned()]
    );
}
