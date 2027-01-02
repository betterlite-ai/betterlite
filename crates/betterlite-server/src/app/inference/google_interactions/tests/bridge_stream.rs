#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::api::responses_stream_primitives::STREAM_DURATION_ENV;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_handler::operation::AsyncResponsesOperation as _;
use betterlite_core::api::responses_handler::streams::{
    AsyncResponsesEventStream, ResponsesAnswer,
};
use betterlite_core::api::responses_transform::request::to_responses_request;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::ports::{SuccessClock, SuccessCost};
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset};
use futures_util::FutureExt as _;
use futures_util::future::{Either, select};
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::sync::{Notify, OnceCell};
use tokio::time::timeout;

use super::super::executors::interaction_executors;
use crate::api::responses_routes::provider::bridge::{BridgedError, ResponsesBridge};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::own_call_logging::tests::{Seen, recorded, register};
use crate::routes::tests::{empty_config, state_in};

const REMAINING: &str = "x-ratelimit-remaining-tokens";
const COMPLETED: &str = r#"{"type":"response.completed","sequence_number":1,"response":{"id":"resp_1","object":"response","created_at":1,"status":"completed","model":"gpt-4o","output":[],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}}"#;
const FAILED: &str = r#"{"type":"response.failed","sequence_number":1,"response":{"id":"resp_1","object":"response","created_at":1,"status":"failed","model":"gpt-4o","output":[],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5},"error":{"code":"server_error","message":"interrupted"}}}"#;

fn bridge() -> ResponsesBridge {
    let environment = BTreeMap::from([(STREAM_DURATION_ENV.to_owned(), "5".to_owned())]);
    let state = state_in(&empty_config(), environment);
    let failure = Arc::new(FailureExit::for_server(&state).unwrap());
    let calls = interaction_executors(&state, &mut Vec::new(), &failure).unwrap();
    ResponsesBridge {
        state,
        limits: ApiLimits::default(),
        rows: Arc::clone(&calls.rows),
        caller: None,
        callbacks: Arc::clone(&calls.resources.callbacks),
        failure,
    }
}

async fn events(
    bridge: &ResponsesBridge,
    event: &str,
) -> Box<dyn AsyncResponsesEventStream<Error = BridgedError>> {
    let headers = [("content-type", "text/event-stream"), (REMAINING, "127")];
    let body = format!("data: {event}\n\n");
    let upstream = serve(reply("200 OK", &headers, &body), Duration::ZERO).unwrap();
    let extras = BTreeMap::from([
        ("stream".to_owned(), JsonValue::Bool(true)),
        (
            "api_base".to_owned(),
            JsonValue::Text(format!("http://{}/v1", upstream.address)),
        ),
    ]);
    let input = JsonValue::Text("hi".to_owned());
    let mut request =
        to_responses_request("openai/gpt-4o", Some(&input), &BTreeMap::new(), &extras).unwrap();
    request.api_key = Some(SecretString::from("sk-bridge"));
    let answer = bridge.aresponses(&request, ()).await.unwrap();
    upstream.finish().unwrap();
    let ResponsesAnswer::Stream(stream) = answer else {
        panic!("expected a live Responses stream");
    };
    stream
}

struct Price;

#[async_trait]
impl SuccessCost for Price {
    async fn response_cost(
        &self,
        _state: &mut LoggingState,
        _result: &SuccessResult,
    ) -> Option<Decimal> {
        Some(Decimal::new(27, 2))
    }

    fn hidden_cost(&self, _state: &mut LoggingState, _result: &SuccessResult, _cost: Decimal) {}
}

#[tokio::test]
async fn bridge_logs_failed_response_usage_and_price() {
    let mut operation = bridge();
    Arc::make_mut(&mut operation.callbacks).cost = Some(Arc::new(Price));
    let seen = recorded(&operation.state);
    let mut stream = events(&operation, FAILED).await;
    assert!(matches!(
        stream.next_event().await,
        Some(Err(BridgedError::Event(_)))
    ));
    drop(stream);
    let logged = seen.drained(&operation.state).await;
    let [Seen::Failure(failure)] = logged.as_slice() else {
        panic!("expected one failed call");
    };
    assert_eq!(failure.payload.total_tokens, 5);
    assert_eq!(failure.payload.response_cost, Decimal::new(27, 2));
}

#[derive(Default)]
struct Clock(AtomicI64);

impl SuccessClock for Clock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::from_timestamp(self.0.load(Ordering::SeqCst), 0)
            .unwrap()
            .fixed_offset()
    }
}

#[tokio::test]
async fn bridge_duration_includes_time_before_the_first_poll() {
    let mut operation = bridge();
    let clock = Arc::new(Clock::default());
    Arc::make_mut(&mut operation.callbacks).clock = Arc::<Clock>::clone(&clock);
    let mut stream = events(&operation, COMPLETED).await;
    clock.0.store(6, Ordering::SeqCst);
    assert!(matches!(
        stream.next_event().await,
        Some(Err(BridgedError::Event(ErrorClass::Timeout(_))))
    ));
}

#[derive(Default)]
struct Success {
    response: OnceCell<Json>,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl CallbackLogger for Success {
    fn callback_name(&self) -> &'static str {
        "bridge_success"
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        _event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.entered.notify_one();
        self.release.notified().await;
        self.response.set(call.response.clone()).unwrap();
        Ok(())
    }
}

#[tokio::test]
async fn bridge_waits_for_success_with_the_provider_headers() {
    let operation = bridge();
    let seen = Arc::new(Success::default());
    register(&operation.state, &seen);
    let mut stream = events(&operation, COMPLETED).await;
    seen.release.notify_one();
    stream.next_event().await.unwrap().unwrap();
    let logged = serde_json::to_value(seen.response.get().unwrap()).unwrap();
    let response = logged.get("response").unwrap_or(&logged);
    let hidden = &response["_hidden_params"];
    assert_eq!(hidden["headers"][REMAINING], "127");
    assert_eq!(hidden["additional_headers"][REMAINING], "127");
    assert_eq!(
        hidden["additional_headers"]["llm_provider-x-ratelimit-remaining-tokens"],
        "127"
    );
}

#[tokio::test]
async fn bridge_shutdown_waits_for_success_after_cancellation() {
    let operation = bridge();
    let seen = Arc::new(Success::default());
    register(&operation.state, &seen);
    let mut stream = events(&operation, COMPLETED).await;
    let next = stream.next_event();
    let wait = timeout(Duration::from_secs(5), seen.entered.notified());
    let Either::Left((entered, pending)) = select(Box::pin(wait), next).await else {
        panic!("completion must wait for the callback");
    };
    entered.unwrap();
    drop(pending);
    drop(stream);
    operation.state.shared.shutdown.start_shutdown();
    let tracker = &operation.state.shared.http.tracker;
    tracker.close();
    assert!(tracker.wait().now_or_never().is_none());
    seen.release.notify_one();
    timeout(Duration::from_secs(5), tracker.wait())
        .await
        .unwrap();
    assert!(seen.response.get().is_some());
}
