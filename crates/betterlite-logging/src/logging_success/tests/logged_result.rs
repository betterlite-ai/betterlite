use std::sync::Arc;

use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset};
use rstest::rstest;

use super::support::{
    CallLog, FakeLogger, Fixture, bare_request, chat_result, correlation, payload, request,
    run_once, state,
};
use crate::fields::payload::StandardLoggingPayload;
use crate::logging_state::LoggingState;
use crate::logging_success::payload_state::standard_logging_object;
use crate::logging_success::ports::{StandardPayloadBuilder, StreamAssembler};
use crate::logging_success::types::{SuccessError, SuccessMode, SuccessResult};

fn assert_success_markers(state: &LoggingState) {
    assert!(state.completion_start_time.is_some());
    assert!(state.model_call_details.contains_key("end_time"));
    assert!(state.model_call_details.contains_key("cache_hit"));
    assert_eq!(
        state.model_call_details.get("log_event_type"),
        Some(&Json::Text("successful_api_call".to_owned()))
    );
}

struct Converter;
impl StreamAssembler for Converter {
    fn logged_result(
        &self,
        state: &mut LoggingState,
        result: SuccessResult,
    ) -> Result<SuccessResult, SuccessError> {
        assert_success_markers(state);
        if result == chat_result() {
            return Err(SuccessError::LoggedResult("invalid body".to_owned()));
        }
        Ok(chat_result())
    }

    fn assemble(
        &self,
        state: &LoggingState,
        result: &SuccessResult,
        _mode: SuccessMode,
    ) -> Option<Json> {
        assert_eq!(result, &chat_result());
        (state.stream == Some(true)).then(|| result.response().clone())
    }
}

impl StandardPayloadBuilder for Converter {
    fn build(
        &self,
        _logging: &LoggingState,
        response: &Json,
        _start: DateTime<FixedOffset>,
        _end: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload> {
        let mut built = payload();
        built.response = Some(response.clone());
        Some(built)
    }
}

#[rstest]
#[case::ordinary("sync", false, "standard_logging_object")]
#[case::streamed("async", true, "async_complete_streaming_response")]
#[tokio::test]
async fn logged_result_reaches_builder_assembler_and_callback(
    #[case] path: &str,
    #[case] stream: bool,
    #[case] key: &str,
) {
    let mut fixture = Fixture::new();
    let calls = Arc::new(CallLog::default());
    fixture.add(&Arc::new(FakeLogger::new("langsmith", &calls)));
    let mut handler = fixture.handler();
    handler.stream_assembler = &Converter;
    handler.payload_builder = &Converter;
    let mut logging = state(Some(stream));
    run_once(
        path,
        &handler,
        &mut logging,
        &mut correlation(),
        &bare_request(SuccessResult::Other(Json::Null)),
    )
    .await;
    assert!(logging.model_call_details.contains_key(key));
    let expected = Some(chat_result().response().clone());
    assert_eq!(
        standard_logging_object(&logging).unwrap().unwrap().response,
        expected
    );
    assert_eq!(
        calls
            .calls()
            .into_iter()
            .map(|call| call.response)
            .collect::<Vec<_>>(),
        [expected]
    );
}

#[rstest]
#[case::sync("sync", false)]
#[case::asynchronous("async", true)]
#[tokio::test]
async fn logged_result_failure_stops_delivery(#[case] path: &str, #[case] stream: bool) {
    let mut fixture = Fixture::new();
    let calls = Arc::new(CallLog::default());
    fixture.add(&Arc::new(FakeLogger::new("langsmith", &calls)));
    let mut handler = fixture.handler();
    handler.stream_assembler = &Converter;
    let mut logging = state(Some(stream));
    run_once(
        path,
        &handler,
        &mut logging,
        &mut correlation(),
        &request(chat_result()),
    )
    .await;
    assert!(logging.completion_start_time.is_some());
    assert!(standard_logging_object(&logging).unwrap().is_none());
    assert_eq!(fixture.builder.builds(), 0);
    assert!(calls.calls().is_empty());
}

#[test]
fn logged_result_defaults_to_the_original() {
    let fixture = Fixture::new();
    let original = SuccessResult::Other(Json::Bool(true));
    let converted = fixture
        .handler()
        .stream_assembler
        .logged_result(&mut state(None), original.clone())
        .unwrap();
    assert_eq!(converted, original);
}
