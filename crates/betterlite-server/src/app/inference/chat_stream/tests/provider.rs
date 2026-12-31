use std::str;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::body::to_bytes;
use axum::http::{HeaderMap, StatusCode};
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_http::error::{HttpError, ProviderFailure, StreamReadError};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use futures_util::stream::{self, StreamExt as _};
use rstest::rstest;
use tokio_util::task::TaskTracker;

use super::super::{ChatStreamInput, chat_stream, stream_caller};
use super::{
    ChunkLog, FIRST, LAST, assert_relay_failure, booted, config, intake_caller, items_over, sse,
};
use crate::routes::completions::streaming::chunks::first_answer;
use crate::server::error::STREAM_FAILURE_MESSAGE;
use crate::state::ServerState;

const REQUEST: &[u8] =
    br#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const PRIVATE: &str = "sk-private-provider-text";

// the client's frames for one upstream answer, through the route's generator and its first-byte answer
async fn streamed(
    state: &Arc<ServerState>,
    upstream: Vec<Result<Vec<u8>, StreamReadError>>,
) -> (StatusCode, String, String) {
    let answer = ChatStreamAnswer {
        body: stream::iter(upstream).boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    };
    let mut request = ChatRequest::parse(REQUEST).unwrap();
    let intake = intake_caller(Some(Arc::clone(state)));
    let caller = stream_caller(&intake, REQUEST, None, &mut request).unwrap();
    let input = ChatStreamInput {
        upstream: answer.body,
        upstream_headers: &answer.upstream_headers,
        caller,
        deployment: state.executor.deployments.first().unwrap(),
        request: &request,
        executor: Arc::clone(&state.executor),
        call_id: "call-provider",
        now: SystemTime::now,
        counter: Arc::clone(&state.chat_calls().unwrap().counter),
    };
    let frames = Box::pin(chat_stream(input)).await.unwrap();
    let response = first_answer(frames, &HeaderMap::new(), false).await;
    let status = response.status();
    let content_type = response.headers()["content-type"]
        .to_str()
        .unwrap()
        .to_owned();
    let body = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    (
        status,
        content_type,
        str::from_utf8(&body).unwrap().to_owned(),
    )
}

// the data of each SSE frame, parsed
fn frames(text: &str) -> Vec<Json> {
    text.split("\n\n")
        .filter(|frame| !frame.is_empty())
        .map(|frame| serde_json::from_str(frame.strip_prefix("data: ").unwrap()).unwrap())
        .collect()
}

fn delta_content(chunk: &Json) -> Option<&str> {
    let Json::Object(fields) = chunk else {
        return None;
    };
    let Some(Json::List(choices)) = fields.get("choices") else {
        return None;
    };
    let Some(Json::Object(choice)) = choices.first() else {
        return None;
    };
    let Some(Json::Object(delta)) = choice.get("delta") else {
        return None;
    };
    let Some(Json::Text(content)) = delta.get("content") else {
        return None;
    };
    Some(content)
}

// a failed follow-up read and the same failure as an SSE event both end the stream on one mapped error frame
#[rstest]
#[case::rate_limit(429, "429", "rate_limit_error", "model", "throttling_error")]
#[case::bad_request(
    400,
    r#""400""#,
    "invalid_request_error",
    "messages",
    "invalid_request_error"
)]
#[tokio::test]
async fn chat_provider_failure(
    #[case] status: u16,
    #[case] code: &str,
    #[case] reported: &str,
    #[case] param: &str,
    #[case] expected: &str,
) {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let message = format!("upstream refused {PRIVATE}");
    let failure = ProviderFailure {
        status,
        error_type: Some(reported.to_owned()),
        param: Some(param.to_owned()),
        message: message.clone(),
    };
    let typed = vec![
        Ok(FIRST.as_bytes().to_vec()),
        Err(StreamReadError::Provider(Box::new(failure))),
        Ok(LAST.as_bytes().to_vec()),
    ];
    let event = format!(
        r#"data: {{"error":{{"message":"{message}","type":"{reported}","param":"{param}","code":{code},"detail":"{PRIVATE}"}}}}"#
    );
    let framed = format!("{event}\n\n");
    let in_band = sse(&[FIRST, &framed, LAST]);
    let error = format!(
        r#"{{"error":{{"message":"{STREAM_FAILURE_MESSAGE}","type":"{expected}","param":"{param}","code":"{status}"}}}}"#
    );
    let terminal: Json = serde_json::from_str(&error).unwrap();
    assert_terminal(streamed(&state, typed).await, &terminal);
    assert_terminal(streamed(&state, in_band).await, &terminal);
}

// the first delta, then the one mapped error frame and nothing after it
fn assert_terminal((answered, content_type, text): (StatusCode, String, String), terminal: &Json) {
    assert_eq!(answered, StatusCode::OK, "{text}");
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
    let written = frames(&text);
    assert_eq!(written.len(), 2, "{text}");
    assert_eq!(delta_content(&written[0]), Some("good"), "{text}");
    assert_eq!(&written[1], terminal, "{text}");
    assert!(!text.contains("bye"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
    assert!(!text.contains(PRIVATE), "{text}");
}

// a broken transport keeps its source and ends the items on the relay's own 500
#[tokio::test]
async fn transport_error_ends_items() {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let log = ChunkLog::default();
    let mut upstream = sse(&[FIRST]);
    upstream.push(Err(HttpError::Timeout));
    upstream.extend(sse(&[LAST]));
    let items: Vec<_> = items_over(&state, upstream, &log, &TaskTracker::new())
        .collect()
        .await;
    assert_eq!(items.len(), 2, "{items:?}");
    assert_relay_failure(items.last(), Some(500));
}
