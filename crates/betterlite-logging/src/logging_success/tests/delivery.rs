use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::support::{
    CallLog, FakeAssembler, FakeBuilder, FakeLogger, FixedClock, Fixture, bare_request,
    chat_result, chunk_result, correlation, parse, payload, request, state, time,
};
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::{LoggerEvent, SuccessCall};
use crate::logging_state::LoggingState;
use crate::logging_success::dispatch::dispatch_success_handlers;
use crate::logging_success::handler::{SuccessHandler, async_success_handler};
use crate::logging_success::owned::OwnedSuccessHandler;
use crate::logging_success::ports::{StandardPayloadBuilder, StreamAssembler, SuccessClock};
use crate::registry::CallbackRegistry;
use crate::registry::Registration;
use crate::registry::identity::CallbackIdentity;
use crate::registry::phases::CallbackList;
use crate::registry::sink::CallbackSink;

fn source_scenario(scenario: &str) -> &str {
    scenario.strip_prefix("bare_").unwrap_or(scenario)
}

#[rstest]
#[case::sync_success("sync_success", "log_success_event", 0)]
#[case::sync_stream_chunk("sync_stream_chunk", "log_stream_event", 0)]
#[case::sync_assembled_stream("sync_assembled_stream", "log_success_event", 1)]
#[case::async_success("async_success", "async_log_success_event", 0)]
#[case::async_stream_chunk("async_stream_chunk", "async_log_stream_event", 0)]
#[case::async_assembled_stream("async_assembled_stream", "async_log_success_event", 1)]
#[case::bare_sync_success("bare_sync_success", "log_success_event", 1)]
#[case::bare_async_success("bare_async_success", "async_log_success_event", 1)]
#[case::bare_sync_stream_chunk("bare_sync_stream_chunk", "log_stream_event", 1)]
#[case::bare_async_stream_chunk("bare_async_stream_chunk", "async_log_stream_event", 1)]
#[tokio::test]
async fn logging_success_behavior_tests_behavior(
    #[case] scenario: &str,
    #[case] expected_event: &str,
    #[case] expected_builds: usize,
) {
    let mut fixture = Fixture::new();
    let calls = Arc::new(CallLog::default());
    let logger = Arc::new(FakeLogger::new("langfuse", &calls));
    fixture.add(&logger);
    let source = source_scenario(scenario);
    let stream = source.contains("stream") || source.contains("chunk");
    let mut state = state(Some(stream));
    if source.starts_with("async") {
        state
            .litellm_params
            .insert("acompletion".to_owned(), Json::Bool(true));
    }
    let result = if source.contains("chunk") {
        chunk_result()
    } else {
        chat_result()
    };
    let request = if scenario.starts_with("bare_") {
        bare_request(result)
    } else {
        request(result)
    };
    let mut correlation = correlation();
    dispatch_success_handlers(&fixture.handler(), &mut state, &mut correlation, &request).await;
    assert_eq!(calls.events(), [expected_event]);
    assert_eq!(calls.calls()[0].stream, stream);
    assert_eq!(fixture.builder.builds(), expected_builds);
    let expected_messages = payload().messages;
    assert_eq!(calls.calls()[0].messages, expected_messages);
}

#[derive(Clone)]
struct Recorded {
    path: &'static str,
    messages: Option<Json>,
    response: Option<Json>,
    call: Option<Arc<SuccessCall>>,
}

struct DetailLogger {
    name: String,
    reads: bool,
    calls: Arc<Mutex<Vec<Recorded>>>,
}

impl DetailLogger {
    fn new(name: &str, reads: bool) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_owned(),
            reads,
            calls: Arc::new(Mutex::new(Vec::new())),
        })
    }

    fn record(
        &self,
        path: &'static str,
        event: &LoggerEvent,
        call: Option<&Arc<SuccessCall>>,
    ) -> Result<(), LoggerError> {
        self.calls.lock().unwrap().push(Recorded {
            path,
            messages: event.payload.messages.clone(),
            response: event.payload.response.clone(),
            call: call.map(Arc::clone),
        });
        Ok(())
    }

    fn calls(&self) -> Vec<Recorded> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl CallbackLogger for DetailLogger {
    fn callback_name(&self) -> &str {
        &self.name
    }

    fn reads_call_details(&self) -> bool {
        self.reads
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.record("async_log_success_event", &event, None)
    }

    async fn async_log_stream_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.record("async_log_stream_event", &event, None)
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.record("async_log_success_call", &event, Some(&call))
    }
}

fn handle(logger: &Arc<DetailLogger>) -> Arc<dyn CallbackLogger> {
    Arc::clone(logger)
}

fn register_detail(fixture: &mut Fixture, logger: &Arc<DetailLogger>) {
    let identity = CallbackIdentity {
        class_name: logger.name.clone(),
        attributes: IndexMap::new(),
    };
    let registration = fixture.register(
        identity,
        CallbackSink::Logger(handle(logger)),
        CallbackList::Success,
    );
    assert_eq!(registration, Registration::Registered);
}

fn async_state(stream: bool) -> LoggingState {
    let mut state = state(Some(stream));
    state
        .litellm_params
        .insert("acompletion".to_owned(), Json::Bool(true));
    state
}

#[tokio::test]
async fn success_call_carries_call_details_and_response() {
    let mut fixture = Fixture::new();
    let logger = DetailLogger::new("shadow", true);
    register_detail(&mut fixture, &logger);
    let mut state = async_state(false);
    let mut correlation = correlation();
    dispatch_success_handlers(
        &fixture.handler(),
        &mut state,
        &mut correlation,
        &request(chat_result()),
    )
    .await;
    let recorded = logger.calls();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].path, "async_log_success_call");
    let call = recorded[0]
        .call
        .as_ref()
        .expect("the logger reads the calls");
    assert_eq!(call.response, chat_result().response().clone());
    assert_eq!(call.call_details, state.model_call_details);
    let Some(Json::Object(stored)) = call.call_details.get("standard_logging_object") else {
        panic!("the call details must carry the standard logging object");
    };
    assert_eq!(stored.get("id"), Some(&Json::Text("chatcmpl-1".to_owned())));
    assert!(!call.message_logging_redacted);
}

fn owned_handler(complete: Json, logger: &Arc<DetailLogger>) -> OwnedSuccessHandler {
    let mut registry = CallbackRegistry::new(10);
    let identity = CallbackIdentity {
        class_name: logger.name.clone(),
        attributes: IndexMap::new(),
    };
    assert_eq!(
        registry.register(
            identity,
            CallbackSink::Logger(handle(logger)),
            CallbackList::Success,
        ),
        Registration::Registered
    );
    let builder = Arc::new(FakeBuilder::returning(Some(payload())));
    let payload_builder: Arc<dyn StandardPayloadBuilder> = Arc::<FakeBuilder>::clone(&builder);
    let stream_assembler: Arc<dyn StreamAssembler> = Arc::new(FakeAssembler {
        complete: Some(complete),
    });
    let clock: Arc<dyn SuccessClock> = Arc::new(FixedClock {
        now: time("2024-01-01T00:00:02+00:00"),
    });
    OwnedSuccessHandler {
        registry: Arc::new(registry),
        payload_builder,
        stream_assembler,
        clock,
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        privacy: Settings::default(),
    }
}

#[tokio::test]
async fn success_call_carries_the_assembled_stream_response() {
    let complete = parse(r#"{"id": "assembled-stream"}"#);
    let logger = DetailLogger::new("shadow", true);
    let owned = owned_handler(complete.clone(), &logger);
    let handler = SuccessHandler::from(&owned);
    let mut state = state(Some(true));
    let mut correlation = correlation();
    async_success_handler(
        &handler,
        &mut state,
        &mut correlation,
        &request(chunk_result()),
    )
    .await;
    let recorded = logger.calls();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].path, "async_log_success_call");
    let call = recorded[0]
        .call
        .as_ref()
        .expect("the logger reads the calls");
    assert_eq!(call.response, complete);
    assert_ne!(*chunk_result().response(), complete);
}

#[tokio::test]
async fn success_call_skipped_for_a_stream_chunk() {
    let mut fixture = Fixture::new();
    let logger = DetailLogger::new("shadow", true);
    register_detail(&mut fixture, &logger);
    let mut state = async_state(true);
    let mut correlation = correlation();
    dispatch_success_handlers(
        &fixture.handler(),
        &mut state,
        &mut correlation,
        &request(chunk_result()),
    )
    .await;
    let recorded = logger.calls();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].path, "async_log_stream_event");
    assert!(recorded[0].call.is_none());
}

#[tokio::test]
async fn success_call_reports_request_redaction() {
    {
        let mut redacted_fixture = Fixture::new();
        redacted_fixture.set_privacy(Settings {
            turn_off_message_logging: true,
            redact_user_api_key_info: false,
        });
        let redacted_logger = DetailLogger::new("shadow", true);
        register_detail(&mut redacted_fixture, &redacted_logger);
        let mut state = async_state(false);
        let mut correlation = correlation();
        dispatch_success_handlers(
            &redacted_fixture.handler(),
            &mut state,
            &mut correlation,
            &request(chat_result()),
        )
        .await;
        let recorded = redacted_logger.calls();
        let call = recorded[0]
            .call
            .as_ref()
            .expect("the logger reads the calls");
        assert!(call.message_logging_redacted);
        assert_ne!(recorded[0].messages, payload().messages);
    }
    {
        let mut plain_fixture = Fixture::new();
        let plain_logger = DetailLogger::new("shadow", true);
        register_detail(&mut plain_fixture, &plain_logger);
        let mut state = async_state(false);
        let mut correlation = correlation();
        dispatch_success_handlers(
            &plain_fixture.handler(),
            &mut state,
            &mut correlation,
            &request(chat_result()),
        )
        .await;
        let recorded = plain_logger.calls();
        let call = recorded[0]
            .call
            .as_ref()
            .expect("the logger reads the calls");
        assert!(!call.message_logging_redacted);
    }
}

#[tokio::test]
async fn success_call_only_for_loggers_that_read_it() {
    let mut fixture = Fixture::new();
    let reading = DetailLogger::new("shadow", true);
    let plain = DetailLogger::new("langfuse", false);
    register_detail(&mut fixture, &reading);
    register_detail(&mut fixture, &plain);
    let mut state = async_state(false);
    let mut correlation = correlation();
    dispatch_success_handlers(
        &fixture.handler(),
        &mut state,
        &mut correlation,
        &request(chat_result()),
    )
    .await;
    let reading_calls = reading.calls();
    assert_eq!(reading_calls.len(), 1);
    assert_eq!(reading_calls[0].path, "async_log_success_call");
    assert!(reading_calls[0].call.is_some());
    let plain_calls = plain.calls();
    assert_eq!(plain_calls.len(), 1);
    assert_eq!(plain_calls[0].path, "async_log_success_event");
    assert!(plain_calls[0].call.is_none());
    assert_eq!(reading_calls[0].response, plain_calls[0].response);
}
