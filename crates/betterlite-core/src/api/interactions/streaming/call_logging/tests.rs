#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::StreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_interactions::types::response::InteractionsStreamChunk;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_interactions::completion::InteractionLoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::{
    StandardPayloadBuilder, StreamAssembler, SuccessClock,
};
use betterlite_logging::logging_success::types::{SuccessMode, SuccessResult};
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_models::api_base_lookup::{ApiBaseError, ApiBaseParams};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, Duration as Seconds, FixedOffset};
use futures_util::StreamExt as _;
use http::{HeaderMap, Method};
use indexmap::IndexMap;
use thiserror::Error;
use tokio_util::task::TaskTracker;
use url::Url;

use super::{CallStreamLogging, StreamHandles};
use crate::api::interactions::contract::records::InteractionsLogging;
use crate::api::interactions::streaming::async_iterator::InteractionsStreamIterator;
use crate::api::interactions::streaming::base::ChunkTransform;
use crate::api::interactions::streaming::records::{InteractionsApiBase, InteractionsStreamSetup};
use crate::api::interactions::streaming::response::InteractionBufferedResponse;
use crate::api::interactions::streaming::sync_iterator::SyncInteractionsStreamIterator;

const PAYLOAD: &str = r#"{
    "id": "interaction-1",
    "trace_id": "trace-1",
    "session_id": "session-1",
    "call_type": "create_interaction",
    "response_cost": 0.0,
    "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "total_tokens": 5,
    "prompt_tokens": 2,
    "completion_tokens": 3,
    "startTime": 1704067200.0,
    "endTime": 1704067201.5,
    "completionStartTime": 1704067200.5,
    "response_time": 1.0,
    "model_map_information": {"model_map_key": "", "model_map_value": null},
    "model": "gemini-2.5-flash",
    "api_base": "https://generativelanguage.googleapis.com",
    "metadata": {},
    "saved_cache_cost": 0.0,
    "request_tags": [],
    "model_parameters": {},
    "hidden_params": {},
    "messages": null,
    "response": {"id": "interaction-1", "status": "completed"}
}"#;

const CREATED: &str = r#"data: {"id":"int_1","event_type":"interaction.created"}"#;
const COMPLETED: &str = r#"data: {"id":"int_1","event_type":"interaction.completed"}"#;

type AsyncStream = InteractionsStreamIterator<StreamResponse, TestConfig, CallStreamLogging>;
type SyncStream =
    SyncInteractionsStreamIterator<InteractionBufferedResponse, TestConfig, CallStreamLogging>;

#[derive(Debug, Error)]
enum TestConfigError {
    #[error("the fixture chunk is not valid JSON")]
    Json(#[source] serde_json::Error),
}

struct TestConfig;

impl ChunkTransform for TestConfig {
    type Error = TestConfigError;

    fn transform_streaming_response(
        &self,
        _model: Option<&str>,
        parsed_chunk: &JsonValue,
        _logging: &mut InteractionsLogging,
    ) -> Result<InteractionsStreamChunk, Self::Error> {
        let encoded = serde_json::to_string(parsed_chunk).map_err(TestConfigError::Json)?;
        let chunk = serde_json::from_str(&encoded).map_err(TestConfigError::Json)?;
        Ok(chunk)
    }
}

struct ParamsApiBase;

impl InteractionsApiBase for ParamsApiBase {
    fn resolve(
        &self,
        _model: &str,
        params: &ApiBaseParams,
    ) -> Result<Option<String>, ApiBaseError> {
        Ok(params.api_base.clone())
    }
}

#[derive(Clone)]
struct BuilderCall {
    response: Json,
    start_time: DateTime<FixedOffset>,
    end_time: DateTime<FixedOffset>,
}

#[derive(Clone)]
struct RecordedEvent {
    handler: &'static str,
    event: Arc<LoggerEvent>,
}

struct Recording {
    outputs: Mutex<Vec<BuilderCall>>,
    results: Mutex<Vec<SuccessResult>>,
    events: Mutex<Vec<RecordedEvent>>,
    async_signal: SyncSender<()>,
    async_wait: Mutex<Receiver<()>>,
}

impl Recording {
    fn outputs(&self) -> Vec<BuilderCall> {
        self.outputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn results(&self) -> Vec<SuccessResult> {
        self.results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn events(&self) -> Vec<RecordedEvent> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

struct RecordingBuilder(Arc<Recording>);

impl StandardPayloadBuilder for RecordingBuilder {
    fn build(
        &self,
        _state: &LoggingState,
        response: &Json,
        start_time: DateTime<FixedOffset>,
        end_time: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload> {
        self.0
            .outputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(BuilderCall {
                response: response.clone(),
                start_time,
                end_time,
            });
        let mut payload: StandardLoggingPayload =
            serde_json::from_str(PAYLOAD).expect("the fixture payload parses");
        payload.response = Some(response.clone());
        Some(payload)
    }
}

struct RecordingAssembler(Arc<Recording>);

impl StreamAssembler for RecordingAssembler {
    fn assemble(
        &self,
        _state: &LoggingState,
        result: &SuccessResult,
        _mode: SuccessMode,
    ) -> Option<Json> {
        self.0
            .results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(result.clone());
        None
    }
}

struct StepClock {
    reads: Mutex<i64>,
}

impl SuccessClock for StepClock {
    fn now(&self) -> DateTime<FixedOffset> {
        let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        let now = ticked(*reads);
        *reads = reads.saturating_add(1);
        now
    }
}

struct RecordingLogger(Arc<Recording>);

impl RecordingLogger {
    fn record(&self, handler: &'static str, event: Arc<LoggerEvent>) {
        self.0
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedEvent { handler, event });
    }
}

#[async_trait]
impl CallbackLogger for RecordingLogger {
    fn callback_name(&self) -> &'static str {
        "recorder"
    }

    fn log_success_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.record("log_success_event", Arc::new(event.clone()));
        Ok(())
    }

    fn log_stream_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        let wait = self
            .0
            .async_wait
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _waited = wait.recv_timeout(Duration::from_secs(1));
        self.record("log_stream_event", Arc::new(event.clone()));
        Ok(())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.record("async_log_success_event", event);
        Ok(())
    }

    async fn async_log_stream_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        thread::yield_now();
        self.record("async_log_stream_event", event);
        let _signaled = self.0.async_signal.try_send(());
        Ok(())
    }
}

struct Harness {
    handles: StreamHandles,
    recording: Arc<Recording>,
}

fn registry(recording: &Arc<Recording>) -> CallbackRegistry {
    let mut registry = CallbackRegistry::new(10);
    let identity = CallbackIdentity {
        class_name: "recorder".to_owned(),
        attributes: IndexMap::new(),
    };
    let logger: Arc<dyn CallbackLogger> = Arc::new(RecordingLogger(Arc::clone(recording)));
    assert_ne!(
        registry.register(
            identity,
            CallbackSink::Logger(logger),
            CallbackList::Callbacks,
        ),
        Registration::SkippedCapacity
    );
    registry
}

fn owned_handler(
    recording: &Arc<Recording>,
    clock: Arc<dyn SuccessClock>,
) -> Arc<OwnedSuccessHandler> {
    Arc::new(OwnedSuccessHandler {
        registry: Arc::new(RwLock::new(registry(recording))),
        payload_builder: Arc::new(RecordingBuilder(Arc::clone(recording))),
        stream_assembler: Arc::new(RecordingAssembler(Arc::clone(recording))),
        clock,
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        privacy: Arc::new(Settings::default()),
        cost: None,
    })
}

fn call_harness(initial: LoggingState) -> Harness {
    let (async_signal, async_wait) = sync_channel(1);
    let recording = Arc::new(Recording {
        outputs: Mutex::new(Vec::new()),
        results: Mutex::new(Vec::new()),
        events: Mutex::new(Vec::new()),
        async_signal,
        async_wait: Mutex::new(async_wait),
    });
    let state = Arc::new(Mutex::new(Some(InteractionLoggingState {
        logging: initial,
        correlation: CorrelationContext::default(),
    })));
    let handles = StreamHandles {
        state,
        callbacks: owned_handler(
            &recording,
            Arc::new(StepClock {
                reads: Mutex::new(0),
            }),
        ),
        tasks: TaskTracker::new(),
    };
    Harness { handles, recording }
}

fn logging_state(litellm_params: IndexMap<String, Json>, stream: Option<bool>) -> LoggingState {
    let mut correlation = CorrelationContext::default();
    LoggingState::new(
        LoggingInit {
            model: "gemini-2.5-flash".to_owned(),
            call_type: "create_interaction".to_owned(),
            start_time: moment(),
            litellm_call_id: "call-1".to_owned(),
            function_id: "function-1".to_owned(),
            messages: None,
            stream,
            litellm_trace_id: None,
            kwargs: IndexMap::new(),
            litellm_params,
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        },
        CorrelationSetup {
            context: &mut correlation,
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds"),
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .expect("the logging state builds")
}

fn moment() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-05-20T00:00:00+00:00").expect("the fixture time parses")
}

fn ticked(seconds: i64) -> DateTime<FixedOffset> {
    let step = Seconds::try_seconds(seconds).expect("the fixture step is small");
    moment()
        .checked_add_signed(step)
        .expect("the fixture time stays in range")
}

fn field<'value>(value: &'value Json, name: &str) -> Option<&'value Json> {
    match value {
        Json::Object(fields) => fields.get(name),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

fn setup(
    logging: CallStreamLogging,
    api_base: &dyn InteractionsApiBase,
) -> InteractionsStreamSetup<'_, TestConfig, CallStreamLogging> {
    InteractionsStreamSetup {
        model: Some("gemini-2.5-flash"),
        config: Arc::new(TestConfig),
        logging,
        litellm_metadata: None,
        custom_llm_provider: None,
        api_base,
    }
}

async fn stream_response(address: SocketAddr) -> StreamResponse {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the client builds");
    let request = OutboundRequest {
        method: Method::GET,
        url: Url::parse(&format!("http://{address}/stream")).expect("the url parses"),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Empty,
        deadline: Duration::from_secs(30),
    };
    client
        .send(request)
        .await
        .expect("the stream response arrives")
}

async fn drain_async(iterator: &mut AsyncStream) -> Vec<InteractionsStreamChunk> {
    let mut events = Vec::new();
    while let Some(item) = iterator.next_chunk().await {
        events.push(item.expect("the chunk decodes"));
    }
    events
}

fn drain_sync(iterator: &mut SyncStream) -> Vec<InteractionsStreamChunk> {
    let mut events = Vec::new();
    while let Some(item) = iterator.next_chunk() {
        events.push(item.expect("the chunk decodes"));
    }
    events
}

fn handlers(recording: &Recording) -> Vec<&'static str> {
    recording
        .events()
        .iter()
        .map(|entry| entry.handler)
        .collect()
}

fn assert_logged_completion(recording: &Recording) {
    let builders = recording.outputs();
    assert_eq!(builders.len(), 1);
    assert_eq!(builders[0].start_time, moment());
    assert_eq!(builders[0].end_time, ticked(1));
    assert_eq!(
        field(&builders[0].response, "id"),
        Some(&Json::Text(String::from("int_1")))
    );
    let seen = recording.events();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].handler, "async_log_stream_event");
    assert!(seen[0].event.stream);
    let response = seen[0]
        .event
        .payload
        .response
        .as_ref()
        .expect("the payload carries the chunk");
    assert_eq!(
        field(response, "event_type"),
        Some(&Json::Text(String::from("interaction.completed")))
    );
    let results = recording.results();
    assert_eq!(results.len(), 1);
    let SuccessResult::Other(chunk) = &results[0] else {
        panic!("the chunk is logged as an unmodelled result");
    };
    assert_eq!(field(chunk, "id"), Some(&Json::Text(String::from("int_1"))));
}

#[tokio::test]
async fn owned_async_stream_moves_into_a_task() {
    let harness = call_harness(logging_state(IndexMap::new(), Some(true)));
    let tasks = harness.handles.tasks.clone();
    let body = format!("{CREATED}\n\n{COMPLETED}\n\n");
    let serving = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &body),
        Duration::ZERO,
    )
    .expect("the fixture upstream starts");
    let response = stream_response(serving.address).await;
    let finished = serving.finish().expect("the fixture upstream answers");
    assert_eq!(finished.line, "GET /stream HTTP/1.1");
    let logging = CallStreamLogging::for_call(harness.handles);
    let iterator = InteractionsStreamIterator::new(response, setup(logging, &ParamsApiBase))
        .expect("the iterator builds");
    let runner = TaskTracker::new();
    let joined = runner.spawn(async move {
        iterator
            .into_stream()
            .map(|item| item.expect("the chunk decodes"))
            .collect::<Vec<_>>()
            .await
    });
    let events = joined.await.expect("the stream task finishes");
    tasks.close();
    tasks.wait().await;
    let kinds: Vec<&str> = events
        .iter()
        .filter_map(|event| event.event_type.as_deref())
        .collect();
    assert_eq!(kinds, vec!["interaction.created", "interaction.completed"]);
    assert_eq!(harness.recording.events().len(), 1);
}

#[tokio::test]
async fn completed_chunk_dispatches_once() {
    let harness = call_harness(logging_state(IndexMap::new(), Some(true)));
    let state = Arc::clone(&harness.handles.state);
    let tasks = harness.handles.tasks.clone();
    let body = format!("{COMPLETED}\n\n");
    let serving = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &body),
        Duration::ZERO,
    )
    .expect("the fixture upstream starts");
    let response = stream_response(serving.address).await;
    serving.finish().expect("the fixture upstream answers");
    let logging = CallStreamLogging::for_call(harness.handles);
    let mut iterator = InteractionsStreamIterator::new(response, setup(logging, &ParamsApiBase))
        .expect("the iterator builds");
    let events = drain_async(&mut iterator).await;
    tasks.close();
    tasks.wait().await;
    assert_eq!(events.len(), 1);
    assert_logged_completion(&harness.recording);
    let held = state.lock().unwrap_or_else(PoisonError::into_inner);
    let restored = held.as_ref().expect("the call's state is put back");
    assert!(
        restored
            .logging
            .model_call_details
            .contains_key("has_dispatched_final_stream_success")
    );
}

#[test]
fn sync_completion_runs_both_handlers() {
    let harness = call_harness(logging_state(IndexMap::new(), Some(true)));
    let logging = CallStreamLogging::for_call(harness.handles);
    let response = InteractionBufferedResponse {
        headers: IndexMap::new(),
        body: format!("{COMPLETED}\n\n").into_bytes(),
    };
    let mut iterator =
        SyncInteractionsStreamIterator::new(response, setup(logging, &ParamsApiBase))
            .expect("the iterator builds");
    let events = drain_sync(&mut iterator);
    assert_eq!(events.len(), 1);
    assert!(iterator.base.finished);
    assert_eq!(
        events[0].event_type.as_deref(),
        Some("interaction.completed")
    );
    assert_eq!(
        handlers(&harness.recording),
        vec!["async_log_stream_event", "log_stream_event"]
    );
    let outputs = harness.recording.outputs();
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0].start_time, moment());
    assert_eq!(outputs[0].end_time, ticked(1));
    assert_eq!(outputs[1].start_time, moment());
    assert_eq!(outputs[1].end_time, ticked(3));
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_completion_in_runtime_runs_both_handlers() {
    let harness = call_harness(logging_state(IndexMap::new(), Some(true)));
    let state = Arc::clone(&harness.handles.state);
    let tasks = harness.handles.tasks.clone();
    let logging = CallStreamLogging::for_call(harness.handles);
    let response = InteractionBufferedResponse {
        headers: IndexMap::new(),
        body: format!("{COMPLETED}\n\n").into_bytes(),
    };
    let runner = TaskTracker::new();
    let joined = runner.spawn_blocking(move || {
        let mut iterator =
            SyncInteractionsStreamIterator::new(response, setup(logging, &ParamsApiBase))
                .expect("the iterator builds");
        assert_eq!(drain_sync(&mut iterator).len(), 1);
        assert!(iterator.base.finished);
    });
    joined.await.expect("the sync driver finishes");
    tasks.close();
    tasks.wait().await;
    assert_eq!(
        handlers(&harness.recording),
        vec!["async_log_stream_event", "log_stream_event"]
    );
    let held = state.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(held.is_some());
}

#[test]
fn hidden_params_read_the_call_litellm_params() {
    let params = IndexMap::from([(
        String::from("api_base"),
        Json::Text(String::from("https://call.test")),
    )]);
    let harness = call_harness(logging_state(params, Some(true)));
    let logging = CallStreamLogging::for_call(harness.handles);
    let response = InteractionBufferedResponse {
        headers: IndexMap::new(),
        body: Vec::new(),
    };
    let iterator = SyncInteractionsStreamIterator::new(response, setup(logging, &ParamsApiBase))
        .expect("the iterator builds");
    assert_eq!(
        iterator.base.hidden_params.api_base.as_deref(),
        Some("https://call.test")
    );
}

#[test]
fn taken_state_skips_logging() {
    let mut harness = call_harness(logging_state(IndexMap::new(), Some(true)));
    harness.handles.state = Arc::new(Mutex::new(None));
    let logging = CallStreamLogging::for_call(harness.handles);
    let response = InteractionBufferedResponse {
        headers: IndexMap::new(),
        body: format!("{COMPLETED}\n\n").into_bytes(),
    };
    let mut iterator =
        SyncInteractionsStreamIterator::new(response, setup(logging, &ParamsApiBase))
            .expect("the iterator builds");
    let events = drain_sync(&mut iterator);
    assert_eq!(events.len(), 1);
    assert!(iterator.base.finished);
    assert!(harness.recording.events().is_empty());
    assert!(harness.recording.outputs().is_empty());
    assert!(harness.recording.results().is_empty());
}

#[tokio::test]
async fn taken_state_skips_async_dispatch() {
    let mut harness = call_harness(logging_state(IndexMap::new(), Some(true)));
    harness.handles.state = Arc::new(Mutex::new(None));
    let tasks = harness.handles.tasks.clone();
    let body = format!("{COMPLETED}\n\n");
    let serving = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &body),
        Duration::ZERO,
    )
    .expect("the fixture upstream starts");
    let response = stream_response(serving.address).await;
    serving.finish().expect("the fixture upstream answers");
    let logging = CallStreamLogging::for_call(harness.handles);
    let mut iterator = InteractionsStreamIterator::new(response, setup(logging, &ParamsApiBase))
        .expect("the iterator builds");
    let events = drain_async(&mut iterator).await;
    tasks.close();
    tasks.wait().await;
    assert_eq!(events.len(), 1);
    assert!(harness.recording.events().is_empty());
    assert!(harness.recording.outputs().is_empty());
    assert!(harness.recording.results().is_empty());
}
