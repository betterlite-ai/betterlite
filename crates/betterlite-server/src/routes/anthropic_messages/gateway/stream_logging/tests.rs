#![cfg(test)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::Request;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_stream_logging::seams::{
    RouteStreamingLogging, StreamSeams as _,
};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, SuccessHandlerDispatch,
};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::Utc;
use futures_util::StreamExt as _;
use futures_util::stream;
use indexmap::IndexMap;

use super::super::GatewayMessagesDispatch;
use super::super::tests::{anthropic_config, anthropic_request, clock, no_interceptors};
use super::{GatewayStreamSeams, NativeStreams};
use crate::api::anthropic_messages_routes::state::{MessagesStreams as _, StreamLog};
use crate::api::anthropic_messages_routes::tests::support::{CALL_ID, logging_state};
use crate::app::inference::shared_stream_ports::ProxyMessagesStreams;
use crate::app::inference::success_logging::SuccessExit;
use crate::guardrails::proxy_stream_wrapper::serve_log::ParkedStreamLogging as _;
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::passthrough_runtime::PassThroughRuntime;
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::deferred_stream::tests::server::{
    GUARD, arm_native, fire_deferred, fired_and_run, guard_post_call, job_parked,
    record_guardrail_run, recorded_runtime, state_counter,
};
use crate::proxy_logging::deferred_stream::tests::support::caller_key;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::state_for;
use crate::shared_stream::call::{SharedCall, SharedSource};
use crate::sse_data_generator::types::{ItemStream, StreamFailure};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

const HELLO: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-3-haiku-20240307\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n";

const THERE: &str = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\" there\"}}\n\n";

const WORLD: &str = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\" world\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

// the upstream chunks a test hands the logged stream, then the end
struct Chunks {
    items: VecDeque<Result<Option<Vec<u8>>, MessagesExecuteError>>,
}

#[async_trait]
impl MessagesExecuteStream for Chunks {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        self.items.pop_front().unwrap_or(Ok(None))
    }
}

fn chunks(items: Vec<Result<Option<Vec<u8>>, MessagesExecuteError>>) -> MessagesEntryResult {
    MessagesEntryResult::Stream(Box::new(Chunks {
        items: VecDeque::from(items),
    }))
}

fn sent(text: &str) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
    Ok(Some(text.as_bytes().to_vec()))
}

fn native_streams(state: &ServerState) -> NativeStreams {
    NativeStreams {
        shared: Arc::clone(&state.shared),
        callbacks: SuccessExit::for_server(state).unwrap().handler,
        redactor: Arc::clone(&state.redactor),
    }
}

// the logs the stream queued have run and the callbacks they started have ended
async fn settled(state: &ServerState, runtime: &PassThroughRuntime) {
    let _flushed = runtime.messages_worker.flush().await;
    drain_tasks(state).await;
}

fn call_id(request: &Mutex<LoggingState>) -> String {
    request
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .litellm_call_id
        .clone()
}

#[tokio::test]
async fn stream_logging_a_native_stream_logs_its_assembled_message_once_under_the_request_call_id()
{
    let body = format!("{HELLO}{THERE}{WORLD}");
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &body),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&anthropic_config(&api_base));
    let (seen, runtime) = recorded_runtime(&state);
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let request = Arc::new(Mutex::new(logging_state()));
    let data = anthropic_request(&api_base, r#","stream":true"#);
    let outcome = dispatch.dispatch(data, Some(Arc::clone(&request))).await;
    let Ok(MessagesOutcome::Stream { mut source, .. }) = outcome else {
        panic!("the call did not stream");
    };
    while let Some(item) = source.items.next().await {
        item.unwrap();
    }
    let _sent = upstream.finish().unwrap();
    settled(&state, &runtime).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, CALL_ID);
    let response = serde_json::to_string(&logged[0].response).unwrap();
    assert!(response.contains("hello there world"), "{response}");
    assert!(response.contains(r#""completion_tokens":5"#), "{response}");
}

#[tokio::test]
async fn stream_logging_a_client_that_drops_after_two_chunks_is_billed_once_from_them() {
    let state = state_for(&anthropic_config("http://127.0.0.1:9"));
    let (seen, runtime) = recorded_runtime(&state);
    let request = Arc::new(Mutex::new(logging_state()));
    let answered = chunks(vec![sent(HELLO), sent(THERE), sent(WORLD)]);
    let MessagesEntryResult::Stream(mut stream) = native_streams(&state).logged(answered, &request)
    else {
        panic!("the stream was not kept a stream");
    };
    assert_eq!(
        stream.next_chunk().await.unwrap(),
        Some(HELLO.as_bytes().to_vec())
    );
    assert_eq!(
        stream.next_chunk().await.unwrap(),
        Some(THERE.as_bytes().to_vec())
    );
    drop(stream);
    settled(&state, &runtime).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, CALL_ID);
    let response = serde_json::to_string(&logged[0].response).unwrap();
    assert!(response.contains("hello there"), "{response}");
    assert!(!response.contains("world"), "{response}");
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
}

#[tokio::test]
async fn stream_logging_an_upstream_error_mid_stream_logs_nothing() {
    let state = state_for(&anthropic_config("http://127.0.0.1:9"));
    let (seen, runtime) = recorded_runtime(&state);
    let request = Arc::new(Mutex::new(logging_state()));
    let broken = MessagesExecuteError::Raised(Box::new(RaisedException {
        class: "InternalServerError".to_owned(),
        message: "the upstream body broke".to_owned(),
        status: Some(500_u16),
        kind: None,
        param: None,
        code: None,
    }));
    let answered = chunks(vec![sent(HELLO), Err(broken)]);
    let MessagesEntryResult::Stream(mut stream) = native_streams(&state).logged(answered, &request)
    else {
        panic!("the stream was not kept a stream");
    };
    assert_eq!(
        stream.next_chunk().await.unwrap(),
        Some(HELLO.as_bytes().to_vec())
    );
    assert!(matches!(
        stream.next_chunk().await,
        Err(MessagesExecuteError::Raised(_))
    ));
    drop(stream);
    settled(&state, &runtime).await;
    assert!(seen.logged().is_empty());
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    assert_eq!(
        call_id(&request),
        CALL_ID,
        "nothing took the request's state"
    );
}

#[tokio::test]
async fn stream_logging_the_seams_route_the_anthropic_stream_and_take_the_state_when_the_log_runs()
{
    let state = state_for(&anthropic_config("http://127.0.0.1:9"));
    let (seen, runtime) = recorded_runtime(&state);
    let request = Arc::new(Mutex::new(logging_state()));
    let seams = GatewayStreamSeams {
        router: Arc::clone(&runtime.streaming.router),
        request: Arc::clone(&request),
        redactor: Arc::clone(&state.redactor),
    };
    let logging_obj = Arc::new(StreamLoggingObject {
        slot: Mutex::new(None),
        dispatch: Arc::new(SuccessHandlerDispatch {
            callbacks: SuccessExit::for_server(&state).unwrap().handler,
        }),
    });
    let now = Utc::now().fixed_offset();
    let logging = seams
        .route_streaming_logging(RouteStreamingLogging {
            logging_obj: Arc::clone(&logging_obj),
            success_handler: Arc::clone(&runtime.passthrough),
            url_route: "/v1/messages",
            request_body: IndexMap::new(),
            endpoint_type: EndpointType::Anthropic,
            start_time: now,
            raw_bytes: vec![format!("{HELLO}{WORLD}").into_bytes()],
            end_time: now,
        })
        .unwrap();
    assert_eq!(
        call_id(&request),
        CALL_ID,
        "the state stays until the log runs"
    );
    logging.await.unwrap();
    assert_ne!(
        call_id(&request),
        CALL_ID,
        "the log took the request's state"
    );
    let complete = logging_obj.read(&mut |slot_state| {
        slot_state
            .model_call_details
            .get("prompt_cache_response_complete")
            .cloned()
    });
    assert_eq!(complete, Some(Some(Json::Bool(true))));
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, CALL_ID);
    assert!(
        serde_json::to_string(&logged[0].response)
            .unwrap()
            .contains("hello world")
    );
}

fn streamed_data() -> JsonObject {
    serde_json::from_str(r#"{"model":"messages-test","stream":true}"#).unwrap()
}

#[tokio::test]
async fn stream_deferred_an_armed_native_stream_logs_once_after_the_fire_with_the_guardrail_run() {
    let state = state_for(&anthropic_config("http://127.0.0.1:9"));
    let (seen, runtime) = recorded_runtime(&state);
    guard_post_call(&state);
    let request = Arc::new(Mutex::new(logging_state()));
    let parking = arm_native(&state, &runtime, &request, RouteType::AnthropicMessages)
        .await
        .expect("a post_call guardrail arms the stream");
    let answered = chunks(vec![sent(HELLO), sent(WORLD)]);
    let MessagesEntryResult::Stream(mut stream) = native_streams(&state).logged(answered, &request)
    else {
        panic!("the stream was not kept a stream");
    };
    while let Some(_chunk) = stream.next_chunk().await.unwrap() {}
    drop(stream);
    settled(&state, &runtime).await;
    assert!(
        seen.logged().is_empty(),
        "the armed stream waits for the fire"
    );
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    assert!(job_parked(&parking), "the finished stream parks its log");
    assert_eq!(call_id(&request), CALL_ID, "the parked log keeps the state");
    record_guardrail_run(&request);
    fire_deferred(&state, &request, &parking);
    fired_and_run(&state, &runtime).await;
    assert!(!job_parked(&parking), "the fire takes the parked log");
    assert_eq!(runtime.worker.stats().accepted, 1);
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, CALL_ID);
    assert_eq!(logged[0].guardrails, vec![GUARD.to_owned()]);
    let response = serde_json::to_string(&logged[0].response).unwrap();
    assert!(response.contains("hello world"), "{response}");
}

#[tokio::test]
async fn stream_deferred_without_a_post_call_guardrail_the_stream_logs_at_its_end() {
    let state = state_for(&anthropic_config("http://127.0.0.1:9"));
    let (seen, runtime) = recorded_runtime(&state);
    let request = Arc::new(Mutex::new(logging_state()));
    assert!(
        arm_native(&state, &runtime, &request, RouteType::AnthropicMessages)
            .await
            .is_none()
    );
    assert!(request.lock().unwrap().parked.job_slot.is_none());
    let answered = chunks(vec![sent(HELLO), sent(WORLD)]);
    let MessagesEntryResult::Stream(mut stream) = native_streams(&state).logged(answered, &request)
    else {
        panic!("the stream was not kept a stream");
    };
    while let Some(_chunk) = stream.next_chunk().await.unwrap() {}
    drop(stream);
    settled(&state, &runtime).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, CALL_ID);
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
}

#[tokio::test]
async fn stream_deferred_a_client_that_leaves_an_armed_stream_is_billed_once_at_once() {
    let state = state_for(&anthropic_config("http://127.0.0.1:9"));
    let (seen, runtime) = recorded_runtime(&state);
    guard_post_call(&state);
    let request = Arc::new(Mutex::new(logging_state()));
    let parking = arm_native(&state, &runtime, &request, RouteType::AnthropicMessages)
        .await
        .expect("a post_call guardrail arms the stream");
    let answered = chunks(vec![sent(HELLO), sent(THERE), sent(WORLD)]);
    let MessagesEntryResult::Stream(mut stream) = native_streams(&state).logged(answered, &request)
    else {
        panic!("the stream was not kept a stream");
    };
    assert!(stream.next_chunk().await.unwrap().is_some());
    assert!(stream.next_chunk().await.unwrap().is_some());
    drop(stream);
    settled(&state, &runtime).await;
    assert!(
        !job_parked(&parking),
        "a dropped client's bill is never parked"
    );
    assert!(parking.take_deferred().is_none());
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    let response = serde_json::to_string(&logged[0].response).unwrap();
    assert!(response.contains("hello there"), "{response}");
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
}

// the arming site cannot tell a native producer from a bridged one, so every streamed request arms while its body lives
#[tokio::test]
async fn stream_deferred_the_messages_streams_arm_a_streamed_request_while_its_body_lives() {
    let state = state_for(&anthropic_config("http://127.0.0.1:9"));
    let (_seen, _runtime) = recorded_runtime(&state);
    guard_post_call(&state);
    let request = Arc::new(Mutex::new(logging_state()));
    let (mut parts, ()) = Request::new(()).into_parts();
    parts.extensions.insert(state_counter(&state));
    let items: ItemStream = stream::empty::<Result<StreamItem, StreamFailure>>().boxed();
    let call = SharedCall {
        source: SharedSource {
            items,
            snapshot: None,
            buffered: None,
        },
        key: UserAPIKeyAuth::clone(&caller_key()),
        request_data: streamed_data(),
        request: Some(parts),
    };
    let log = StreamLog {
        state: Arc::clone(&request),
        exit: SuccessExit::for_server(&state).unwrap(),
    };
    let streams = ProxyMessagesStreams {
        state: Arc::clone(&state),
        redactor: None,
    };
    let body = streams.serve(call, None, Some(log)).await;
    let held = request.lock().unwrap();
    assert!(held.parked.on_complete.is_some());
    assert!(
        held.parked
            .job_slot
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some()
    );
    drop(held);
    drop(body);
    drain_tasks(&state).await;
    assert!(request.lock().unwrap().parked.on_complete.is_none());
}
