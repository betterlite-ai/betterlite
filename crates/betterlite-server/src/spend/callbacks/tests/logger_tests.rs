#![cfg(test)]

use std::fs::{File, read_to_string};
use std::path::Path;
use std::sync::Arc;

use betterlite_config::collector::{CollectorSettings, UnavailablePolicy};
use betterlite_core::cost::batch_status::RequestCounts;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::collector_producer::SpendEventProducer;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::spend_bodies::session::SpendTimestamp;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::subscriber::{DefaultGuard, set_default};

use super::super::event::{SuccessCall, from_logger_event};
use super::super::logger::{CALLBACK_NAME, ProxyDbLogger, in_process_fallback};
use super::super::response::CallbackResponse;
use super::{cost, harness};
use crate::spend::callbacks::tracker::CostTracker;

fn payload(call_type: &str, response: Option<Json>) -> StandardLoggingPayload {
    let text = format!(
        r#"{{"id":"payload","trace_id":"trace","session_id":"session","litellm_call_id":"call-1","call_type":"{call_type}","stream":true,"response_cost":2.5,"status":"success","status_fields":{{"llm_api_status":"success","guardrail_status":"not_run"}},"custom_llm_provider":"openai","total_tokens":0,"prompt_tokens":0,"completion_tokens":0,"startTime":1767313445,"endTime":1767313446,"completionStartTime":0,"response_time":0,"model_map_information":{{}},"model":"gpt-test","api_base":"https://api.example","metadata":{{"user_api_key_hash":"hashed-key","user_api_key_user_id":"u1","user_api_key_end_user_id":"eu1"}},"cache_hit":true,"saved_cache_cost":0,"request_tags":[],"end_user":"eu1","model_parameters":{{}},"hidden_params":{{}}}}"#
    );
    let mut payload: StandardLoggingPayload =
        serde_json::from_str(&text).expect("the logging payload");
    payload.response = response;
    payload
}

fn event(call_type: &str, response: Option<Json>, stream: bool) -> Arc<LoggerEvent> {
    let mut metadata = IndexMap::new();
    metadata.insert("agent_id".to_owned(), Json::Text("agent-1".to_owned()));
    metadata.insert("billing_agent_id".to_owned(), Json::Null);
    metadata.insert(
        "actor_agent_id".to_owned(),
        Json::Text("actor-1".to_owned()),
    );
    metadata.insert(
        "user_api_key".to_owned(),
        Json::Text("hashed-key".to_owned()),
    );
    metadata.insert(
        "user_api_key_user_id".to_owned(),
        Json::Text("u1".to_owned()),
    );
    metadata.insert(
        "user_api_key_team_id".to_owned(),
        Json::Text("t1".to_owned()),
    );
    metadata.insert(
        "user_api_key_end_user_id".to_owned(),
        Json::Text("eu1".to_owned()),
    );
    let mut dynamic = JsonObject::new();
    dynamic.insert("k".to_owned(), Json::Text("v".to_owned()));
    Arc::new(LoggerEvent {
        payload: Arc::new(payload(call_type, response)),
        dynamic_params: Arc::new(Json::Object(dynamic)),
        litellm_metadata: Arc::new(metadata),
        stream,
        guardrail_snapshot: None,
    })
}

fn producer(tracker: &Arc<CostTracker>, tasks: &TaskTracker) -> Arc<Mutex<SpendEventProducer>> {
    let settings = CollectorSettings {
        enabled: true,
        address: "unix:///var/run/litellm/collector.sock".to_owned(),
        buffer_size: 1000,
        on_unavailable: UnavailablePolicy::Drop,
        drain_timeout_seconds: Decimal::TEN,
        connect_timeout_seconds: Decimal::ONE,
        job_role: None,
    };
    let started =
        SpendEventProducer::build(&settings, in_process_fallback(Arc::clone(tracker)), tasks)
            .expect("the collector settings")
            .expect("an enabled collector builds a producer");
    Arc::new(Mutex::new(started))
}

fn capture_log(path: &Path) -> DefaultGuard {
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(Arc::new(File::create(path).expect("the log file")))
        .finish();
    set_default(subscriber)
}

fn response_object() -> Json {
    let mut fields = JsonObject::new();
    fields.insert("id".to_owned(), Json::Text("resp-1".to_owned()));
    Json::Object(fields)
}

fn batch_response() -> Json {
    serde_json::from_str(
        r#"{"status":"completed","output_file_id":"file-1","request_counts":{"total":10,"completed":10}}"#,
    )
    .expect("the batch body")
}

fn assert_text(object: &JsonObject, key: &str, value: &str) {
    assert_eq!(object.get(key), Some(&Json::Text(value.to_owned())));
}

fn assert_mapping_response(call: &SuccessCall, response: &Json) {
    assert!(matches!(
        &call.response,
        CallbackResponse::Mapping(body)
            if body.get("id") == Some(&Json::Text("resp-1".to_owned()))
    ));
    assert_eq!(
        call.kwargs.get("complete_streaming_response"),
        Some(response)
    );
}

fn assert_standard_and_base(call: &SuccessCall) {
    let standard = match call.kwargs.get("standard_logging_object") {
        Some(Json::Object(fields)) => fields,
        _ => panic!("the standard payload is an object"),
    };
    assert_text(standard, "model", "gpt-test");
    assert_text(&call.kwargs, "call_type", "acompletion");
    assert_text(&call.kwargs, "model", "gpt-test");
    assert_text(&call.kwargs, "litellm_trace_id", "trace");
    assert_eq!(call.kwargs.get("stream"), Some(&Json::Bool(true)));
    assert_eq!(call.kwargs.get("cache_hit"), Some(&Json::Bool(true)));
    assert_eq!(call.kwargs.get("response_cost"), Some(&cost(2.5)));
    assert_text(&call.kwargs, "litellm_call_id", "call-1");
    assert_text(&call.kwargs, "custom_llm_provider", "openai");
}

fn assert_metadata_fields(call: &SuccessCall) {
    let params = match call.kwargs.get("litellm_params") {
        Some(Json::Object(fields)) => fields,
        _ => panic!("litellm_params is an object"),
    };
    let internal = match params.get("litellm_metadata") {
        Some(Json::Object(fields)) => fields,
        _ => panic!("the payload metadata is an object"),
    };
    assert_text(internal, "user_api_key_hash", "hashed-key");
    assert_text(internal, "agent_id", "agent-1");
    assert_text(internal, "actor_agent_id", "actor-1");
    assert_eq!(internal.get("billing_agent_id"), None);
    let outer = match params.get("metadata") {
        Some(Json::Object(fields)) => fields,
        _ => panic!("the event metadata is an object"),
    };
    assert_text(outer, "user_api_key", "hashed-key");
}

fn assert_payload_fields(call: &SuccessCall) {
    let params = match call.kwargs.get("litellm_params") {
        Some(Json::Object(fields)) => fields,
        _ => panic!("litellm_params is an object"),
    };
    assert_text(params, "api_base", "https://api.example");
    assert_text(params, "custom_llm_provider", "openai");
    assert_text(params, "litellm_call_id", "call-1");
    assert_text(params, "user_api_key_end_user_id", "eu1");
}

fn assert_dynamic_params(call: &SuccessCall) {
    let dynamic = match call.kwargs.get("standard_callback_dynamic_params") {
        Some(Json::Object(fields)) => fields,
        _ => panic!("the dynamic params are an object"),
    };
    assert_text(dynamic, "k", "v");
}

fn assert_times(call: &SuccessCall) {
    let start = DateTime::<Utc>::from_timestamp(1_767_313_445, 0).expect("the start time");
    let end = DateTime::<Utc>::from_timestamp(1_767_313_446, 0).expect("the end time");
    assert_eq!(call.start_time, SpendTimestamp::Aware(start.fixed_offset()));
    assert_eq!(call.end_time, SpendTimestamp::Aware(end.fixed_offset()));
}

#[test]
fn from_logger_event_rebuilds_the_callback_kwargs() {
    let response = response_object();
    let event = event("acompletion", Some(response.clone()), true);
    let call = from_logger_event(&event).expect("the success call");
    assert_mapping_response(&call, &response);
    assert_standard_and_base(&call);
    assert_metadata_fields(&call);
    assert_payload_fields(&call);
    assert_dynamic_params(&call);
    assert_times(&call);
}

#[test]
fn a_batch_event_is_classified_with_its_counts() {
    let response: Json = serde_json::from_str(
        r#"{"status":"in_progress","output_file_id":"file-1","request_counts":{"total":10,"completed":2}}"#,
    )
    .expect("the batch body");
    let event = event("aretrieve_batch", Some(response), false);
    let call = from_logger_event(&event).expect("the success call");
    let batch = call.response.batch_status().expect("a batch status");
    assert_eq!(batch.status, "in_progress");
    assert_eq!(batch.output_file_id, Some("file-1"));
    assert_eq!(
        batch.request_counts,
        Some(RequestCounts {
            total: 10,
            completed: 2,
        })
    );
    assert!(call.response.body().is_none());
}

#[test]
fn the_proxy_logger_reports_its_registered_name() {
    let harness = harness(true);
    let logger = ProxyDbLogger::new(Arc::clone(&harness.tracker), None, CancellationToken::new());
    assert_eq!(logger.callback_name(), CALLBACK_NAME);
}

#[tokio::test]
async fn the_proxy_logger_offloads_an_offloadable_event() {
    let harness = harness(true);
    let producer = producer(&harness.tracker, &harness.tasks);
    let logger = ProxyDbLogger::new(
        Arc::clone(&harness.tracker),
        Some(Arc::clone(&producer)),
        CancellationToken::new(),
    );
    logger
        .async_log_success_event(event("acompletion", None, false))
        .await
        .expect("the event is accepted");
    assert!(harness.recorder.names().is_empty());
    assert_eq!(producer.lock().await.stats().queued, 1_u64);
    drop(logger);
    drop(producer);
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn the_proxy_logger_tracks_a_non_offloadable_event_in_process() {
    let harness = harness(true);
    let producer = producer(&harness.tracker, &harness.tasks);
    let logger = ProxyDbLogger::new(
        Arc::clone(&harness.tracker),
        Some(Arc::clone(&producer)),
        CancellationToken::new(),
    );
    let folder = tempfile::tempdir().expect("a temp folder");
    let path = folder.path().join("log");
    let guard = capture_log(&path);
    logger
        .async_log_success_event(event("aretrieve_batch", Some(batch_response()), false))
        .await
        .expect("the event is accepted");
    drop(guard);
    let written = read_to_string(&path).expect("the written log");
    assert!(!written.contains("event not buildable"));
    assert!(harness.recorder.names().iter().any(|name| name == "write"));
    assert_eq!(producer.lock().await.stats().queued, 0_u64);
    drop(logger);
    drop(producer);
    harness.tasks.close();
    harness.tasks.wait().await;
}
