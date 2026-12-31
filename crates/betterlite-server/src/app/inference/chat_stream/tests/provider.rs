use std::sync::Arc;
use std::time::{Duration, SystemTime};
use std::{io, str};

use axum::body::{Bytes, to_bytes};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header::CONTENT_TYPE};
use axum::response::Response;
use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_error::envelope::WireField;
use betterlite_http::error::{FailureMapping, HttpError, ProviderFailure, StreamReadError};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::stream::SseParser;
use betterlite_server_base::first_byte_sse::open_sse_before_first_byte;
use betterlite_server_management::{
    messages_first_chunk::answer::first_chunk_answer,
    shared_stream::{call::StreamAbort, sse::Emitted},
};
use futures_util::stream::{self, BoxStream, StreamExt as _};
use rstest::rstest;
use tokio_util::task::TaskTracker;

use super::super::{ChatStreamInput, chat_stream, stream_caller};
use super::{
    ChunkLog, FIRST, LAST, assert_relay_failure, booted, config, intake_caller, items_over, sse,
};
use crate::server::error::STREAM_FAILURE_MESSAGE;
use crate::state::ServerState;

const REQUEST: &[u8] =
    br#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const PRIVATE: &str = "sk-private-provider-text";
const UNAVAILABLE: &str = r#""type":null,"param":null,"code":"429""#;
const REFUSED: &str = "data: {\"error\":{\"message\":\"upstream refused\",\"code\":429}}\n\n";
const NO_HEALTHY: &str =
    "data: {\"error\":{\"message\":\"No healthy deployment available\",\"code\":400}}\n\n";
const TAG_ROUTING: &str = "data: {\"error\":{\"message\":\"Not allowed to access model due to tags configuration\",\"code\":400}}\n\n";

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
    let response = first_response(frames).await;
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

async fn first_response(frames: BoxStream<'static, Result<Bytes, io::Error>>) -> Response {
    open_sse_before_first_byte(
        async move {
            let body = frames.map(|frame| {
                frame.map(Emitted::Frame).map_err(|_error| StreamAbort {
                    status: 500,
                    detail: String::from(STREAM_FAILURE_MESSAGE),
                })
            });
            Ok(first_chunk_answer(body.boxed(), HeaderMap::new(), None, false).await)
        },
        None,
        "text/event-stream",
        None,
    )
    .await
    .unwrap()
}

// an SSE client drops an event that misses its closing blank line, so the parser must leave nothing behind
fn frames(text: &str) -> Vec<Json> {
    let mut parser = SseParser::default();
    let events = parser.push(text.as_bytes()).unwrap();
    assert!(parser.finish().is_empty(), "{text}");
    events
        .iter()
        .map(|event| serde_json::from_slice(event).unwrap())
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

fn terminal(fields: &str) -> Json {
    let error = format!(r#"{{"error":{{"message":"{STREAM_FAILURE_MESSAGE}",{fields}}}}}"#);
    serde_json::from_str(&error).unwrap()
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
        code: None,
        status: Some(status),
        error_type: WireField::Text(reported.to_owned()),
        param: WireField::Text(param.to_owned()),
        message: message.clone(),
        mapping: FailureMapping::Raw,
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
    let fields = format!(r#""type":"{expected}","param":"{param}","code":"{status}""#);
    let expected_frame = terminal(&fields);
    assert_terminal(streamed(&state, typed).await, &expected_frame);
    assert_terminal(streamed(&state, in_band).await, &expected_frame);
}

#[rstest]
#[case::string_error(br#"{"error":"No healthy deployment available"}"#, None, UNAVAILABLE)]
#[case::plain(
    b"No healthy deployment available sk-private-provider-text",
    None,
    UNAVAILABLE
)]
#[case::quoted(br#""No healthy deployment available""#, None, UNAVAILABLE)]
#[case::flat(
    br#"{"message":"No healthy deployment available","code":503}"#,
    None,
    UNAVAILABLE
)]
#[case::latin1(
    b"{\"error\":{\"message\":\"priv\xe9 sk-private-provider-text\",\"type\":\"invalid_request_error\",\"param\":\"messages\"}}",
    Some(HeaderValue::from_static("application/json; charset=iso-8859-1")),
    r#""type":"invalid_request_error","param":"messages","code":"400""#
)]
#[tokio::test]
async fn follow_up_refusal(
    #[case] body: &[u8],
    #[case] mime: Option<HeaderValue>,
    #[case] fields: &str,
) {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let response = UpstreamResponse {
        status: 400,
        headers: HeaderMap::from_iter(mime.map(|value| (CONTENT_TYPE, value))),
        body: body.to_vec(),
    };
    let refused = ChatMcpError::Completion(ChatError::Provider {
        response: Box::new(response),
    });
    let read = StreamReadError::from(refused);
    assert_eq!(read.status(), Some(400));
    let diagnostic = format!("{read:?} {read}");
    assert!(!diagnostic.contains("No healthy"));
    assert!(!diagnostic.contains(PRIVATE));
    let upstream = vec![
        Ok(FIRST.as_bytes().to_vec()),
        Err(read),
        Ok(LAST.as_bytes().to_vec()),
    ];
    assert_terminal(streamed(&state, upstream).await, &terminal(fields));
}

// after the first delta a symbolic or absent code still forwards the event's body, ProxyException's phrases set the code, and a credential in type or param is redacted
#[rstest]
#[case::symbolic_rate_limit(
    r#"{"message":"Rate limit reached","type":"requests","param":"model","code":"rate_limit_exceeded"}"#,
    r#""type":"throttling_error","param":"model","code":"429""#
)]
#[case::absent_code(
    r#"{"message":"Rate limit reached","param":"model"}"#,
    r#""type":"throttling_error","param":"model","code":"429""#
)]
#[case::no_healthy_deployment(
    r#"{"message":"No healthy deployment available","code":400}"#,
    r#""type":null,"param":null,"code":"429""#
)]
#[case::string_no_deployment(
    r#""No healthy deployment available""#,
    r#""type":null,"param":null,"code":"429""#
)]
#[case::tag_routing(
    r#"{"message":"Not allowed to access model due to tags configuration","code":400}"#,
    r#""type":null,"param":null,"code":"401""#
)]
#[case::credentials(
    r#"{"message":"refused","type":"sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","param":"sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","code":400}"#,
    r#""type":"REDACTED","param":"REDACTED","code":"400""#
)]
#[case::nested_routing_message(
    r#"{"code":400,"error":{"message":"No deployments available"}}"#,
    r#""type":null,"param":null,"code":"429""#
)]
#[tokio::test]
async fn chat_error_event_fields(#[case] reported: &str, #[case] fields: &str) {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let event = format!("data: {{\"error\":{reported}}}\n\n");
    let answered = streamed(&state, sse(&[FIRST, &event, LAST])).await;
    assert!(!answered.2.contains("sk-aaaa"), "{}", answered.2);
    assert_terminal(answered, &terminal(fields));
}

// before the first delta a provider failure still answers as the relay's 500, typed or as an event, and ProxyException's routing phrases set no code there
#[rstest]
#[case::typed(vec![Err(StreamReadError::Provider(Box::new(ProviderFailure { code: None, status: Some(429), error_type: WireField::MISSING, param: WireField::MISSING, message: String::from("upstream refused"), mapping: FailureMapping::Raw })))])]
#[case::in_band(sse(&[REFUSED]))]
#[case::no_healthy_deployment(sse(&[NO_HEALTHY]))]
#[case::tag_routing(sse(&[TAG_ROUTING]))]
#[tokio::test]
async fn chat_failure_before_content(#[case] upstream: Vec<Result<Vec<u8>, StreamReadError>>) {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let (answered, _, text) = streamed(&state, upstream).await;
    assert_eq!(answered, StatusCode::INTERNAL_SERVER_ERROR, "{text}");
}

// the first delta, then the one mapped error frame and nothing after it
fn assert_terminal((answered, content_type, text): (StatusCode, String, String), last: &Json) {
    assert_eq!(answered, StatusCode::OK, "{text}");
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
    let written = frames(&text);
    assert_eq!(written.len(), 2, "{text}");
    assert_eq!(delta_content(&written[0]), Some("good"), "{text}");
    assert_eq!(&written[1], last, "{text}");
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
