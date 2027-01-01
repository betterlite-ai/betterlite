#![cfg(test)]

use std::collections::BTreeMap;
use std::mem;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use chrono::{TimeDelta, Utc};
use indexmap::IndexMap;
use rstest::rstest;
use uuid::Uuid;

use super::OwnCallLogging;
use crate::app::inference::router_completion::tests::state_from;
use crate::pre_call::route_type::RouteType;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::ServerState;

const ANSWER: &str = r#"{"id":"answer","model":"gpt-4o","created":1,"object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}]}"#;

#[derive(Debug)]
pub(crate) enum Seen {
    Success(Arc<LoggerEvent>),
    Failure(Arc<LoggerEvent>),
}

// the asynchronous success and failure hooks, the ones each call's should_run_logging keeps to once
#[derive(Default)]
pub(crate) struct Recorder(Mutex<Vec<Seen>>);

#[async_trait]
impl CallbackLogger for Recorder {
    fn callback_name(&self) -> &'static str {
        "own_call_events"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.0.lock().unwrap().push(Seen::Success(event));
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.0.lock().unwrap().push(Seen::Failure(event));
        Ok(())
    }
}

impl Recorder {
    pub(crate) async fn drained(&self, state: &ServerState) -> Vec<Seen> {
        drain_tasks(state).await;
        mem::take(&mut *self.0.lock().unwrap())
    }
}

// the success wiring and the failure runtime both read the server's one callback registry
pub(crate) fn register<Logger>(state: &ServerState, logger: &Arc<Logger>)
where
    Logger: CallbackLogger + 'static,
{
    let identity = CallbackIdentity {
        class_name: logger.callback_name().to_owned(),
        attributes: IndexMap::new(),
    };
    let sink: Arc<dyn CallbackLogger> = Arc::<Logger>::clone(logger);
    let registration = state.shared.callbacks.write().unwrap().register(
        identity,
        CallbackSink::Logger(sink),
        CallbackList::Callbacks,
    );
    assert_eq!(registration, Registration::Registered);
}

pub(crate) fn recorded(state: &ServerState) -> Arc<Recorder> {
    let seen = Arc::new(Recorder::default());
    register(state, &seen);
    seen
}

fn arguments(extra: &str) -> RequestMap {
    serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","messages":[{{"role":"user","content":"hi"}}]{extra}}}"#
    ))
    .unwrap()
}

fn logging() -> (Arc<ServerState>, Arc<Recorder>, OwnCallLogging) {
    let state = state_from("model_list: []\n", &BTreeMap::new());
    let seen = recorded(&state);
    let logging = OwnCallLogging::for_server(&state).unwrap();
    (state, seen, logging)
}

fn fresh_id(id: &str) -> Uuid {
    let parsed = Uuid::parse_str(id).unwrap();
    assert_eq!(parsed.get_version_num(), 4_usize);
    parsed
}

#[tokio::test]
async fn own_call_state_keeps_the_arguments_call_id() {
    let (_state, _seen, logging) = logging();
    let built = logging
        .state(
            &arguments(r#","litellm_call_id":"call-1""#),
            RouteType::Completion,
        )
        .unwrap();
    assert_eq!(built.litellm_call_id, "call-1");
}

#[rstest]
#[case::absent("")]
#[case::null(r#","litellm_call_id":null"#)]
#[case::number(r#","litellm_call_id":7"#)]
#[tokio::test]
async fn own_call_state_without_a_text_id_gets_a_fresh_uuid_each_time(#[case] extra: &str) {
    let (_state, _seen, logging) = logging();
    let request = arguments(extra);
    let first = logging.state(&request, RouteType::Completion).unwrap();
    let second = logging.state(&request, RouteType::Completion).unwrap();
    assert_ne!(
        fresh_id(&first.litellm_call_id),
        fresh_id(&second.litellm_call_id)
    );
}

#[rstest]
#[case::completion(RouteType::Completion, "acompletion")]
#[case::speech(RouteType::Speech, "aspeech")]
#[case::rerank(RouteType::Rerank, "arerank")]
#[tokio::test]
async fn own_call_state_logs_the_route_type_as_its_call_type(
    #[case] route_type: RouteType,
    #[case] call_type: &str,
) {
    let (_state, _seen, logging) = logging();
    let built = logging.state(&arguments(""), route_type).unwrap();
    assert_eq!(built.call_type, call_type);
    assert_eq!(built.model, "openai/gpt-4o");
}

#[tokio::test]
async fn own_call_state_puts_the_metadata_in_litellm_params() {
    let (_state, _seen, logging) = logging();
    let built = logging
        .state(
            &arguments(r#","metadata":{"origin":"suggester"}"#),
            RouteType::Completion,
        )
        .unwrap();
    let Some(Json::Object(metadata)) = built.litellm_params.get("metadata") else {
        panic!("the metadata should land in litellm_params");
    };
    assert_eq!(
        metadata.get("origin"),
        Some(&Json::Text("suggester".to_owned()))
    );
}

#[tokio::test]
async fn own_call_state_refuses_a_bad_session_id_before_any_log() {
    let (state, seen, logging) = logging();
    let error = logging
        .state(
            &arguments(r#","litellm_session_id":5"#),
            RouteType::Completion,
        )
        .unwrap_err();
    assert!(error.to_string().contains("litellm_session_id"));
    assert!(seen.drained(&state).await.is_empty());
}

#[tokio::test]
async fn own_call_start_records_the_id_and_dispatch_writes_it_into_the_arguments() {
    let (_state, _seen, logging) = logging();
    let request = arguments("");
    let started = logging.start(&request).unwrap();
    let kept = started.state.lock().unwrap();
    let id = Json::Text(kept.litellm_call_id.clone());
    assert_eq!(kept.litellm_params.get("litellm_call_id"), Some(&id));
    assert_eq!(kept.call_type, "acompletion");
    drop(kept);
    assert!(!request.contains_key("litellm_call_id"));
    assert!(started.deferred.lock().unwrap().is_none());
    let mut dispatched = arguments("");
    let handle = logging.start_dispatch(&mut dispatched).unwrap();
    let logged = Json::Text(handle.state.lock().unwrap().litellm_call_id.clone());
    assert_ne!(logged, id);
    assert_eq!(dispatched.get("litellm_call_id"), Some(&logged));
}

#[tokio::test]
async fn own_call_served_reaches_the_success_logger_once() {
    let (state, seen, logging) = logging();
    let handle = logging.start(&arguments("")).unwrap();
    let answer = serde_json::from_str::<Json>(ANSWER).unwrap();
    let end = Utc::now().fixed_offset();
    logging.served(&handle, SuccessResult::Chat(answer.clone()), end);
    logging.served(&handle, SuccessResult::Chat(answer), end);
    let events = seen.drained(&state).await;
    let [Seen::Success(logged)] = events.as_slice() else {
        panic!("expected one success, got {events:?}");
    };
    let id = handle.state.lock().unwrap().litellm_call_id.clone();
    assert_eq!(logged.payload.litellm_call_id.as_deref(), Some(id.as_str()));
    assert_eq!(logged.payload.call_type, "acompletion");
    assert!(!handle.state.lock().unwrap().deferred.defer_async_logging);
}

#[tokio::test]
async fn own_call_failed_reaches_the_failure_logger_once_per_state() {
    let (state, seen, logging) = logging();
    let handle = logging.start(&arguments("")).unwrap();
    let error = CallError::from(plain_error("the provider is down"));
    let start = handle.state.lock().unwrap().start_time;
    let end = start.checked_add_signed(TimeDelta::seconds(2)).unwrap();
    logging.failed(&handle, &error, start, end).await;
    logging.failed(&handle, &error, start, end).await;
    let events = seen.drained(&state).await;
    let [Seen::Failure(failed)] = events.as_slice() else {
        panic!("expected one failure, got {events:?}");
    };
    let id = handle.state.lock().unwrap().litellm_call_id.clone();
    assert_eq!(failed.payload.litellm_call_id.as_deref(), Some(id.as_str()));
    let info = failed.payload.error_information.as_ref().unwrap();
    assert_eq!(
        info.error_class.as_ref().unwrap().as_deref(),
        Some("Exception")
    );
}
