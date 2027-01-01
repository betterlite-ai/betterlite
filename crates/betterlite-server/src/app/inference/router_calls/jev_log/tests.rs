#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_models::decisions::Json;
use betterlite_router::jev_classifier::logging::{
    JevLogError, JevLogRecord, JevResponseObserver as _,
};
use betterlite_server_ops::pass_through_lifecycle::request_prep::errors::PassThroughError;
use betterlite_server_ops::pass_through_lifecycle::request_prep::logging::{
    LoggingObjectFactory, LoggingObjectSpec, PassThroughLoggingObject,
};
use indexmap::IndexMap;
use rstest::rstest;

use super::{ProxyJevObserver, log_params};
use crate::app::inference::router_completion::tests::state_from;
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::app::pass_through::routes::deps::handler::Collaborators;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::passthrough_runtime::PassThroughRuntime;

const CONFIG: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n";
const ROUTE: &str = "https://api.typesafe.ai/v1/systemone";

#[derive(Default)]
struct Successes {
    calls: Mutex<Vec<(Arc<LoggerEvent>, Arc<SuccessCall>)>>,
}

impl Successes {
    fn all(&self) -> Vec<(Arc<LoggerEvent>, Arc<SuccessCall>)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl CallbackLogger for Successes {
    fn callback_name(&self) -> &'static str {
        "jev_successes"
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((event, call));
        Ok(())
    }
}

// the production factory, keeping what each Logging(...) was asked to start with
struct Specs {
    inner: Arc<dyn LoggingObjectFactory>,
    seen: Mutex<Vec<(String, String, String, bool, String)>>,
}

impl LoggingObjectFactory for Specs {
    fn create(
        &self,
        spec: &LoggingObjectSpec<'_>,
    ) -> Result<Arc<PassThroughLoggingObject>, PassThroughError> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((
                spec.model.to_owned(),
                spec.call_type.to_owned(),
                spec.function_id.to_owned(),
                spec.stream,
                spec.message.to_owned(),
            ));
        self.inner.create(spec)
    }
}

struct Logged {
    observer: ProxyJevObserver,
    runtime: Arc<PassThroughRuntime>,
    successes: Arc<Successes>,
    specs: Arc<Specs>,
}

// the recorder is installed before the runtime is built, so the runtime's success handler reaches it
fn logged() -> Logged {
    let state = state_from(CONFIG, &BTreeMap::new());
    let successes = Arc::new(Successes::default());
    record_successes(&state, &successes);
    let runtime = shared_runtime(&state).unwrap();
    let specs = Arc::new(Specs {
        inner: Collaborators::new(&state).unwrap().logs,
        seen: Mutex::new(Vec::new()),
    });
    let factory: Arc<dyn LoggingObjectFactory> = Arc::<Specs>::clone(&specs);
    let observer = ProxyJevObserver {
        runtime: Arc::clone(&runtime),
        logs: factory,
        call_id: || "jev-call-id".to_owned(),
    };
    Logged {
        observer,
        runtime,
        successes,
        specs,
    }
}

fn object(text: &str) -> IndexMap<String, Json> {
    serde_json::from_str(text).unwrap()
}

fn record() -> JevLogRecord {
    let started_at = SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(1_700_000_000_u64))
        .unwrap();
    JevLogRecord {
        model: "typesafe/jev-latest".to_owned(),
        message_content: "hello".to_owned(),
        call_type: "pass_through_endpoint",
        function_id: "jev_classifier",
        trace_id: Some("trace-1".to_owned()),
        session_id: Some("session-1".to_owned()),
        turn_off_message_logging: Some(false),
        metadata: object(r#"{"team": "blue", "litellm_internal_call_origin": "x"}"#),
        user: Some("alice".to_owned()),
        request_body_model: "jev-latest".to_owned(),
        url_route: ROUTE.to_owned(),
        custom_llm_provider: "typesafe",
        response_model: Some("jev-latest".to_owned()),
        response_body: object(
            r#"{"answers": [], "usage": {"input_tokens": 3, "output_tokens": 4}, "model": "jev-latest"}"#,
        ),
        status: 200_u16,
        started_at,
        finished_at: started_at
            .checked_add(Duration::from_millis(250_u64))
            .unwrap(),
    }
}

fn text(value: Option<&Json>) -> Option<&str> {
    match value {
        Some(Json::Text(found)) => Some(found.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

#[tokio::test]
async fn jev_log_queues_one_pass_through_success() {
    let logs = logged();
    logs.observer.observe(&record()).unwrap();
    logs.runtime.stop_workers().await;
    let calls = logs.successes.all();
    let [(event, call)] = calls.as_slice() else {
        panic!("one success must be logged, got {}", calls.len());
    };
    assert_eq!(event.payload.call_type, "pass_through_endpoint");
    assert_eq!(event.payload.model, "typesafe/jev-latest");
    assert_eq!(
        event.payload.custom_llm_provider.as_deref(),
        Some("typesafe")
    );
    assert_eq!(event.payload.total_tokens, 7_i64);
    assert_eq!(text(call.call_details.get("user")), Some("alice"));
    assert_eq!(
        text(call.call_details.get("litellm_trace_id")),
        Some("trace-1")
    );
    assert_eq!(
        text(call.call_details.get("litellm_call_id")),
        Some("jev-call-id")
    );
    let seen = logs.specs.seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![(
            "typesafe/jev-latest".to_owned(),
            "pass_through_endpoint".to_owned(),
            "jev_classifier".to_owned(),
            false,
            "hello".to_owned(),
        )]
    );
}

#[tokio::test]
async fn jev_log_sends_the_params_as_litellm_params() {
    let logs = logged();
    logs.observer.observe(&record()).unwrap();
    logs.runtime.stop_workers().await;
    let (_event, call) = logs.successes.all().remove(0);
    let Some(Json::Object(params)) = call.call_details.get("litellm_params") else {
        panic!("the logged call has no litellm_params");
    };
    assert_eq!(text(params.get("litellm_session_id")), Some("session-1"));
    assert_eq!(
        params.get("turn_off_message_logging"),
        Some(&Json::Bool(false))
    );
    let Some(Json::Object(metadata)) = params.get("metadata") else {
        panic!("the logged litellm_params carry no metadata");
    };
    assert_eq!(text(metadata.get("team")), Some("blue"));
    // only Logging(kwargs=params) fills the standard callback params from the flag
    let Some(Json::Object(dynamic)) = call.call_details.get("standard_callback_dynamic_params")
    else {
        panic!("the logged call has no standard_callback_dynamic_params");
    };
    assert_eq!(
        dynamic.get("turn_off_message_logging"),
        Some(&Json::Bool(false))
    );
}

#[tokio::test]
async fn jev_log_without_a_parent_trace_keeps_its_own() {
    let logs = logged();
    let mut untraced = record();
    untraced.trace_id = None;
    untraced.session_id = None;
    untraced.user = None;
    logs.observer.observe(&untraced).unwrap();
    logs.runtime.stop_workers().await;
    let (event, call) = logs.successes.all().remove(0);
    let own = text(call.call_details.get("litellm_trace_id")).unwrap();
    assert!(!own.is_empty());
    assert_ne!(own, "trace-1");
    assert_eq!(event.payload.trace_id, own);
    assert_eq!(call.call_details.get("user"), Some(&Json::Null));
}

#[tokio::test]
async fn jev_log_a_body_without_usage_still_logs() {
    let logs = logged();
    let mut bare = record();
    bare.response_body = object(r#"{"answers": []}"#);
    logs.observer.observe(&bare).unwrap();
    logs.runtime.stop_workers().await;
    let calls = logs.successes.all();
    let [(event, _call)] = calls.as_slice() else {
        panic!("one success must be logged, got {}", calls.len());
    };
    assert_eq!(event.payload.call_type, "pass_through_endpoint");
    assert_eq!(event.payload.model, "typesafe/jev-latest");
}

#[rstest]
#[case::credentials_in_the_base(
    "https://user:token@proxy.example/v1/systemone?key=jev-signed-secret",
    "https://proxy.example/v1/systemone"
)]
#[case::camel_case_token_in_the_query(
    "https://proxy.example/v1/systemone?accessToken=jev-signed-secret&route=eu",
    "https://proxy.example/v1/systemone"
)]
#[case::credential_in_the_fragment(
    "https://proxy.example/v1/systemone#access_token=jev-signed-secret",
    "https://proxy.example/v1/systemone"
)]
#[case::langfuse_in_the_base(
    "https://proxy.example/langfuse/jev/v1/systemone",
    "https://proxy.example/langfuse/jev/v1/systemone"
)]
#[tokio::test]
async fn jev_log_a_custom_base_logs_one_typesafe_success_at_its_masked_url(
    #[case] base: &str,
    #[case] logged_url: &str,
) {
    let logs = logged();
    let mut custom = record();
    custom.url_route = base.to_owned();
    logs.observer.observe(&custom).unwrap();
    logs.runtime.stop_workers().await;
    let calls = logs.successes.all();
    let [(event, call)] = calls.as_slice() else {
        panic!("one success must be logged, got {}", calls.len());
    };
    assert_eq!(
        event.payload.custom_llm_provider.as_deref(),
        Some("typesafe")
    );
    assert_eq!(event.payload.total_tokens, 7_i64);
    let Some(Json::Object(payload)) = call.call_details.get("passthrough_logging_payload") else {
        panic!("the logged call has no passthrough_logging_payload");
    };
    assert_eq!(text(payload.get("url")), Some(logged_url));
    let details = serde_json::to_string(&call.call_details).unwrap();
    assert!(!details.contains("user:token"), "{details}");
    assert!(!details.contains("jev-signed-secret"), "{details}");
    let upstream = call
        .upstream
        .as_ref()
        .map(|exchange| exchange.request.url.to_string());
    assert!(
        upstream
            .as_deref()
            .is_none_or(|url| !url.contains("user:token") && !url.contains("jev-signed-secret")),
        "{upstream:?}"
    );
}

#[tokio::test]
async fn jev_log_a_route_that_is_not_a_url_answers_dispatch() {
    let logs = logged();
    let mut broken = record();
    broken.url_route = "systemone".to_owned();
    let error = logs.observer.observe(&broken).unwrap_err();
    logs.runtime.stop_workers().await;
    assert!(matches!(error, JevLogError::Dispatch { .. }), "{error}");
    assert!(logs.successes.all().is_empty());
}

#[tokio::test]
async fn jev_log_a_stopped_worker_answers_dispatch() {
    let logs = logged();
    logs.runtime.stop_workers().await;
    let error = logs.observer.observe(&record()).unwrap_err();
    let JevLogError::Dispatch { message } = error else {
        panic!("a refused job must answer Dispatch: {error}");
    };
    assert!(message.contains("Closed"), "{message}");
    assert!(logs.successes.all().is_empty());
}

#[test]
fn jev_log_params_follow_litellm_order() {
    let params = log_params(&record());
    let keys: Vec<&str> = params.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "metadata",
            "litellm_session_id",
            "litellm_trace_id",
            "turn_off_message_logging"
        ]
    );
    assert_eq!(text(params.get("litellm_trace_id")), Some("trace-1"));
    assert_eq!(
        params.get("metadata"),
        Some(&Json::Object(record().metadata))
    );
}

#[test]
fn jev_log_params_drop_absent_session_ids_and_null_the_flag() {
    let mut detached = record();
    detached.trace_id = None;
    detached.session_id = None;
    detached.turn_off_message_logging = None;
    let params = log_params(&detached);
    let keys: Vec<&str> = params.keys().map(String::as_str).collect();
    assert_eq!(keys, ["metadata", "turn_off_message_logging"]);
    assert_eq!(params.get("turn_off_message_logging"), Some(&Json::Null));
}
