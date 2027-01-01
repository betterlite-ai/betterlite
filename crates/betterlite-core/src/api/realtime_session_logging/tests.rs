#![cfg(test)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_error::normalize::Normalizer;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::exporter_options::failure_counter::CallbackFailureCounter;
use betterlite_logging::logging_failure::blocking_executor::BlockingFailureExecutor;
use betterlite_logging::logging_metadata::base64::Base64Truncator;
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::payload::builder::{PayloadBuilder, PayloadBuilderConfig};
use betterlite_logging::payload::deps::{PayloadSettings, PayloadSources};
use betterlite_logging::payload::emit::{EmitSettings, StdoutEmitter};
use betterlite_logging::payload::lifecycle::{LoggingLifecycle, LoggingLifecycleConfig};
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_logging::worker::{
    Callback as _, DEFAULT_EVENT_TIMEOUT, DEFAULT_SHUTDOWN_DRAIN, DEFAULT_TIMEOUT_SUMMARY_WINDOW,
    LoggingWorker, WorkerSettings,
};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use rstest::rstest;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;

use super::Settlement;
use super::queue::{RealtimeLogJob, RealtimeLogQueue};
use super::slot::LogState;
use super::{PreCallSettings, RealtimeLoggingObject, RealtimeLoggingParts};
use crate::api::realtime_backend_relay::relay::FAILURE_LOGGED_KEY;
use crate::api::realtime_backend_relay::source::BackendRefusal;
use crate::api::realtime_backend_relay::source::RealtimeFailureDispatch as _;
use crate::api::realtime_session_state::logging::RealtimeLogging as _;
use crate::api::realtime_session_state::logging::RealtimeSuccessQueue as _;
use crate::api::realtime_session_state::logging::SUCCESS_LOGGED_KEY;
use crate::api::realtime_session_state::logging::{SessionInput, SuccessWork};
use crate::api::realtime_websocket_route::Cleanup;
use tokio::time::timeout;

struct RecordingLogger {
    name: &'static str,
    successes: Mutex<Vec<Arc<LoggerEvent>>>,
    failures: Mutex<Vec<Arc<LoggerEvent>>>,
    entered: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

impl RecordingLogger {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            successes: Mutex::new(Vec::new()),
            failures: Mutex::new(Vec::new()),
            entered: Mutex::new(None),
            release: Mutex::new(None),
        }
    }

    // The test holds the success event open until it has written a detail the work must keep.
    fn hold_success(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, entrance) = oneshot::channel();
        let (release, released) = oneshot::channel();
        *self.entered.lock().unwrap_or_else(PoisonError::into_inner) = Some(entered);
        *self.release.lock().unwrap_or_else(PoisonError::into_inner) = Some(released);
        (entrance, release)
    }

    fn successes(&self) -> Vec<Arc<LoggerEvent>> {
        self.successes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn failures(&self) -> Vec<Arc<LoggerEvent>> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl CallbackLogger for RecordingLogger {
    fn callback_name(&self) -> &str {
        self.name
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.successes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        let entered = self
            .entered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(signal) = entered
            && signal.send(()).is_err()
        {
            tracing::warn!("the recording logger's entrance signal was dropped");
        }
        let release = self
            .release
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(waiter) = release
            && waiter.await.is_err()
        {
            tracing::warn!("the recording logger's release signal was dropped");
        }
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        Ok(())
    }
}

struct Harness {
    object: RealtimeLoggingObject,
    recorder: Arc<RecordingLogger>,
}

fn start() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00").expect("the fixture time parses")
}

fn realtime_state() -> LoggingState {
    LoggingState::new(
        LoggingInit {
            model: "gpt-4o-realtime-preview".to_owned(),
            call_type: "_arealtime".to_owned(),
            start_time: start(),
            litellm_call_id: "call-realtime-1".to_owned(),
            function_id: "function-realtime-1".to_owned(),
            messages: None,
            stream: None,
            litellm_trace_id: Some("trace-realtime-1".to_owned()),
            kwargs: IndexMap::new(),
            litellm_params: IndexMap::new(),
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        },
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds"),
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .expect("the realtime session's logging state builds")
}

fn redactor() -> Arc<Redactor> {
    Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds"))
}

fn payload_builder() -> PayloadBuilder {
    PayloadBuilder::new(PayloadBuilderConfig {
        sources: Arc::new(PayloadSources::default()),
        settings: PayloadSettings::default(),
        redactor: redactor(),
        normalizer: Arc::new(Normalizer::new().expect("the normalizer builds")),
        truncator: Base64Truncator::new(0).expect("the truncator builds"),
        privacy: Arc::new(Settings::default()),
    })
}

fn registry_with(recorder: &Arc<RecordingLogger>) -> Arc<RwLock<CallbackRegistry>> {
    let mut registry = CallbackRegistry::new(16);
    let logger: Arc<dyn CallbackLogger> = Arc::<RecordingLogger>::clone(recorder);
    let sink = CallbackSink::Logger(logger);
    let identity = CallbackIdentity {
        class_name: recorder.callback_name().to_owned(),
        attributes: IndexMap::new(),
    };
    assert_eq!(
        registry.register(identity, sink, CallbackList::Callbacks),
        Registration::Registered
    );
    Arc::new(RwLock::new(registry))
}

fn harness() -> Harness {
    let recorder = Arc::new(RecordingLogger::new("realtime_recorder"));
    let registry = registry_with(&recorder);
    let lifecycle = Arc::new(LoggingLifecycle::new(LoggingLifecycleConfig {
        registry: Arc::clone(&registry),
        payload: payload_builder(),
        stream_assembler: Arc::new(ChatStreamAssembler),
        success_clock: Arc::new(SystemClock),
        failure_clock: Arc::new(SystemClock),
        executor: Arc::new(BlockingFailureExecutor {
            tasks: TaskTracker::new(),
        }),
        baseline: None,
        flush: None,
        special_listeners: Vec::new(),
        deployment_listeners: Vec::new(),
        counters: Vec::<Arc<dyn CallbackFailureCounter + Send + Sync>>::new(),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        emitter: Arc::new(StdoutEmitter {
            settings: EmitSettings::default(),
        }),
        cost: None,
    }));
    let object = RealtimeLoggingObject::new(RealtimeLoggingParts {
        lifecycle,
        registry,
        redactor: redactor(),
        pre_call: PreCallSettings::default(),
        input_callbacks: Vec::new(),
        state: realtime_state(),
        correlation: CorrelationContext::default(),
    });
    Harness { object, recorder }
}

fn messages() -> Vec<IndexMap<String, Json>> {
    vec![IndexMap::from([
        ("role".to_owned(), Json::Text("user".to_owned())),
        ("content".to_owned(), Json::Text("hello".to_owned())),
    ])]
}

fn take_state(object: &RealtimeLoggingObject) -> Option<LogState> {
    let mut held = object
        .inner
        .slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    held.state.take()
}

#[derive(Clone, Copy, Debug)]
enum Frame {
    Text,
    Record,
}

#[rstest]
#[case::text_frame(Frame::Text)]
#[case::record_frame(Frame::Record)]
#[tokio::test]
async fn pre_call_writes_the_frame_and_the_pre_call_event(#[case] frame: Frame) {
    let harness = harness();
    let record = IndexMap::from([("type".to_owned(), Json::Text("session.update".to_owned()))]);
    let (input, logged) = match frame {
        Frame::Text => (SessionInput::Text("hello"), Json::Text("hello".to_owned())),
        Frame::Record => (SessionInput::Record(&record), Json::Object(record.clone())),
    };
    harness.object.pre_call(&input, "");
    assert_eq!(harness.object.detail("input"), Some(logged));
    assert_eq!(
        harness.object.detail("log_event_type"),
        Some(Json::Text("pre_api_call".to_owned()))
    );
}

#[tokio::test]
async fn the_success_work_runs_one_async_success_with_the_session_messages() {
    let harness = harness();
    let transcript = messages();
    let recorded_messages = Json::List(transcript.iter().cloned().map(Json::Object).collect());
    let tools = Json::List(vec![Json::Object(IndexMap::from([(
        "type".to_owned(),
        Json::Text("function".to_owned()),
    )]))]);
    harness
        .object
        .record_model_call_detail("messages", recorded_messages.clone());
    harness
        .object
        .record_model_call_detail("realtime_tools", tools.clone());
    harness.object.dispatch_success_handlers(&transcript).await;
    let events = harness.recorder.successes();
    assert_eq!(events.len(), 1, "one async success event");
    assert_eq!(
        events[0].payload.response.as_ref(),
        Some(&recorded_messages)
    );
    assert_eq!(
        events[0].payload.messages, None,
        "the realtime state keeps no messages field, so the payload logs none"
    );
    assert_eq!(events[0].payload.call_type, "_arealtime");
    assert!(
        !events[0].stream,
        "a realtime session is not a streamed call"
    );
    assert_eq!(harness.object.detail("messages"), Some(recorded_messages));
    assert_eq!(harness.object.detail("realtime_tools"), Some(tools));
    assert_eq!(
        harness.object.detail("log_event_type"),
        Some(Json::Text("successful_api_call".to_owned()))
    );
}

#[tokio::test]
async fn a_detail_written_while_the_success_work_holds_the_state_is_kept() {
    let harness = harness();
    let (entrance, release) = harness.recorder.hold_success();
    let work = harness.object.dispatch_success_handlers(&messages());
    let mut tasks = JoinSet::new();
    tasks.spawn(work);
    entrance.await.expect("the success logger runs");
    assert_eq!(
        harness.object.detail("model"),
        None,
        "the dispatch owns the state"
    );
    harness
        .object
        .record_model_call_detail("late_arrival", Json::Bool(true));
    harness
        .object
        .record_model_call_detail("late_arrival", Json::Text("newer".to_owned()));
    assert_eq!(
        harness.object.detail("late_arrival"),
        Some(Json::Text("newer".to_owned())),
        "the newest queued write answers before the state returns"
    );
    release.send(()).expect("the logger is waiting");
    tasks
        .join_next()
        .await
        .expect("the work finishes")
        .expect("the work does not abort");
    let state = take_state(&harness.object).expect("the work put the state back");
    assert_eq!(
        state.logging.model_call_details.get("late_arrival"),
        Some(&Json::Text("newer".to_owned())),
        "the queued writes reached the state in order"
    );
    assert_eq!(
        state.logging.model_call_details.get("log_event_type"),
        Some(&Json::Text("successful_api_call".to_owned()))
    );
}

#[tokio::test]
async fn a_detail_recorded_before_the_dispatch_stays_readable_while_it_holds_the_state() {
    let harness = harness();
    harness
        .object
        .record_model_call_detail("realtime_session_success_logged", Json::Bool(true));
    let (entrance, release) = harness.recorder.hold_success();
    let mut tasks = JoinSet::new();
    tasks.spawn(harness.object.dispatch_success_handlers(&messages()));
    entrance.await.expect("the success logger runs");
    assert_eq!(
        harness.object.detail("realtime_session_success_logged"),
        Some(Json::Bool(true)),
        "a key recorded before the dispatch stays readable while it holds the state"
    );
    release.send(()).expect("the logger is waiting");
    tasks
        .join_next()
        .await
        .expect("the work finishes")
        .expect("the work does not abort");
}

#[rstest]
#[case::policy_violation_is_an_error(1008, "ConnectionClosedError")]
#[case::going_away_is_ok(1001, "ConnectionClosedOK")]
#[case::normal_closure_is_ok(1000, "ConnectionClosedOK")]
#[case::no_status_received_is_ok(1005, "ConnectionClosedOK")]
#[case::abnormal_closure_is_an_error(1006, "ConnectionClosedError")]
#[case::protocol_error_is_an_error(1002, "ConnectionClosedError")]
#[tokio::test]
async fn a_refusal_reaches_the_failure_log_with_its_close_code(
    #[case] code: u16,
    #[case] class: &str,
) {
    let harness = harness();
    let refusal = BackendRefusal {
        code,
        message: format!("upstream websocket closed with code {code}"),
    };
    harness
        .object
        .dispatch_failure_handlers(&refusal, true)
        .await;
    let events = harness.recorder.failures();
    assert_eq!(events.len(), 1, "one async failure event");
    let information = events[0]
        .payload
        .error_information
        .as_ref()
        .expect("the failure payload carries error information");
    assert_eq!(information.error_code, Some(Some(code.to_string())));
    assert_eq!(information.error_class, Some(Some(class.to_owned())));
    assert_eq!(
        information
            .error_message
            .as_ref()
            .and_then(Option::as_deref),
        Some(refusal.message.as_str()),
        "the refusal's message reaches the payload"
    );
    assert_eq!(
        information.traceback,
        Some(Some(String::new())),
        "a refused session logs no Python traceback"
    );
    assert!(
        events[0].payload.end_time > events[0].payload.start_time,
        "the failure log is stamped with the failure clock's time"
    );
}

#[tokio::test]
async fn a_dispatch_while_another_holds_the_state_is_skipped() {
    let harness = harness();
    let (entrance, release) = harness.recorder.hold_success();
    let mut tasks = JoinSet::new();
    tasks.spawn(harness.object.dispatch_success_handlers(&messages()));
    entrance.await.expect("the first success logger runs");
    harness.object.dispatch_success_handlers(&messages()).await;
    assert_eq!(
        harness.recorder.successes().len(),
        1,
        "a success work that finds the state out logs nothing"
    );
    let refusal = BackendRefusal {
        code: 1000,
        message: "the backend closed the websocket".to_owned(),
    };
    harness
        .object
        .dispatch_failure_handlers(&refusal, true)
        .await;
    assert!(
        harness.recorder.failures().is_empty(),
        "a failure work that finds the state out logs nothing"
    );
    release.send(()).expect("the logger is waiting");
    tasks
        .join_next()
        .await
        .expect("the work finishes")
        .expect("the work does not abort");
    assert_eq!(
        harness.object.detail("log_event_type"),
        Some(Json::Text("successful_api_call".to_owned())),
        "the held dispatch put the state back"
    );
}

#[tokio::test]
async fn a_full_realtime_queue_rejects_the_second_work() {
    let worker = Arc::new(
        LoggingWorker::start(WorkerSettings {
            max_queue_size: 1,
            concurrency: 1,
            event_timeout: DEFAULT_EVENT_TIMEOUT,
            shutdown_drain: DEFAULT_SHUTDOWN_DRAIN,
            timeout_summary_window: DEFAULT_TIMEOUT_SUMMARY_WINDOW,
        })
        .expect("the worker starts"),
    );
    let queue = RealtimeLogQueue {
        worker: Arc::clone(&worker),
    };
    assert_eq!(
        RealtimeLogJob {
            work: Box::pin(async {})
        }
        .name(),
        "realtime_session_log"
    );
    let ran = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ran);
    let first: SuccessWork = Box::pin(async move {
        flag.store(true, Ordering::SeqCst);
    });
    let rejected: SuccessWork = Box::pin(async {});
    assert!(queue.enqueue(first), "the empty queue accepts the work");
    assert!(!queue.enqueue(rejected), "a full queue rejects the work");
    let report = worker.flush().await;
    assert_eq!(report.completed, 1);
    assert!(ran.load(Ordering::SeqCst), "the accepted work runs");
    let shutdown = worker.stop().await;
    assert_eq!(shutdown.completed, 1);
}

#[tokio::test]
async fn state_back_after_dispatch() {
    let harness = harness();
    let (entrance, release) = harness.recorder.hold_success();
    let mut tasks = JoinSet::new();
    tasks.spawn(harness.object.dispatch_success_handlers(&messages()));
    entrance.await.unwrap();
    assert!(harness.object.take_state().is_none());
    harness
        .object
        .record_model_call_detail("pending", Json::Bool(true));
    release.send(()).unwrap();
    tasks.join_next().await.unwrap().unwrap();
    let returned = harness.object.take_state().unwrap();
    assert_eq!(
        returned.model_call_details.get("pending"),
        Some(&Json::Bool(true))
    );
    assert!(harness.object.take_state().is_none());
}

#[tokio::test]
async fn state_back_drains_writes() {
    let object = harness().object;
    let state = take_state(&object).unwrap();
    object.record_model_call_detail("late", Json::Bool(false));
    object.record_model_call_detail("late", Json::Bool(true));
    object.inner.slot.lock().unwrap().state = Some(state);
    let returned = object.take_state().unwrap();
    assert_eq!(
        returned.model_call_details.get("late"),
        Some(&Json::Bool(true))
    );
}

#[rstest]
#[case::success(SUCCESS_LOGGED_KEY, Cleanup::SuccessLogged)]
#[case::failure(FAILURE_LOGGED_KEY, Cleanup::FailureLogged)]
#[tokio::test]
async fn state_back_deadline_during_drain(#[case] key: &str, #[case] expected: Cleanup) {
    let shared = Mutex::new(harness().object.take_state().unwrap());
    let active = harness();
    let (entrance, release) = active.recorder.hold_success();
    let worker = Arc::new(LoggingWorker::start(WorkerSettings::default()).unwrap());
    let queue = RealtimeLogQueue {
        worker: Arc::clone(&worker),
    };
    assert!(queue.enqueue(active.object.dispatch_success_handlers(&messages())));
    entrance.await.unwrap();
    let attempt = async {
        let _settlement = Settlement {
            logging: &active.object,
            shared: &shared,
        };
        active
            .object
            .record_model_call_detail(key, Json::Bool(true));
        worker.stop().await
    };
    timeout(Duration::from_millis(10), attempt)
        .await
        .unwrap_err();
    let details = shared.into_inner().unwrap().model_call_details;
    let cleanup = Cleanup::logged(
        details.get(SUCCESS_LOGGED_KEY).cloned(),
        details.get(FAILURE_LOGGED_KEY).cloned(),
    );
    assert_eq!(cleanup, expected);
    release.send(()).unwrap();
    cleanup
        .run(
            async {
                assert_eq!(key, FAILURE_LOGGED_KEY);
                Ok::<(), ()>(())
            },
            async { panic!("released parallel slot twice") },
        )
        .await
        .unwrap();
}
