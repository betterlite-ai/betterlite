#![cfg(test)]

use std::collections::VecDeque;
use std::future::pending;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_logging::payload::response::object_field;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_sdk::router_completion::types::{RouterError, RouterStream};
use futures_util::FutureExt as _;
use rstest::rstest;

use super::{ChatSource, NativeRouterChatStream, close_chat, next_json};
use super::{TEXT_FAILURE, TextFailure, TextSource, masked, stream_error};

const SERVER: &str = r#"{"family":"internal_server","message":"The server had an error processing your request.","model":"gpt-4o","provider":"openai","body_code":"server_error"}"#;
const CONNECTION: &str = r#"{"family":"api_connection","message":"provider failed","model":"gpt-4o","provider":"openai"}"#;
const BAD_REQUEST: &str = r#"{"family":"bad_request","message":"max_tokens too large","model":"gpt-4o","provider":"openai","body_type":"invalid_request_error"}"#;

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn class(text: &str) -> ErrorClass {
    serde_json::from_str(text).unwrap()
}

fn raised(error: &RouterError, failure: TextFailure) -> Json {
    json(&serde_json::to_string(&stream_error(error, failure)).unwrap())
}

fn fallback(
    cause: &str,
    partial: &str,
    first: bool,
    body: Option<Json>,
) -> (RouterError, TextFailure) {
    let caught = mid_stream_failure(
        class(cause),
        partial.to_owned(),
        first,
        "gpt-4o",
        Some("openai"),
    );
    let failure = TextFailure {
        cause: caught.original,
        body,
    };
    (RouterError::from(caught.class), failure)
}

#[rstest]
#[case::server_error_before_any_chunk(
    SERVER,
    "",
    true,
    "InternalServerError",
    (
        r#"{"message":"The server had an error processing your request.","code":"server_error","extra":1}"#,
        r#"{"message":"The server had an error processing your request.","code":"server_error","extra":1}"#
    )
)]
#[case::connection_error_after_a_chunk(
    CONNECTION,
    "hi",
    false,
    "APIConnectionError",
    (r#"{"message":"provider failed","code":503}"#, "null")
)]
fn fallback_payload_carries_the_mapped_cause(
    #[case] cause: &str,
    #[case] partial: &str,
    #[case] first: bool,
    #[case] kind: &str,
    #[case] exchange: (&str, &str),
) {
    let (sent, body) = exchange;
    let (error, failure) = fallback(cause, partial, first, Some(json(sent)));
    let payload = raised(&error, failure);
    let field = |value: &Json, name: &str| object_field(value, name).cloned();
    assert_eq!(
        field(&payload, "type"),
        Some(json(r#""MidStreamFallbackError""#))
    );
    assert_eq!(field(&payload, "status_code"), Some(json("500")));
    assert_eq!(
        field(&payload, "generated_content"),
        Some(Json::Text(partial.to_owned()))
    );
    assert_eq!(
        field(&payload, "is_pre_first_chunk"),
        Some(Json::Bool(first))
    );
    let original = field(&payload, "original").unwrap();
    assert_eq!(field(&original, "type"), Some(Json::Text(kind.to_owned())));
    assert_eq!(field(&original, "status_code"), Some(json("500")));
    assert_eq!(field(&original, "body"), Some(json(body)));
}

#[test]
fn a_router_original_raises_without_stream_state() {
    let (mut error, failure) = fallback(SERVER, "hi", false, None);
    error.original = Some(Box::new(class(CONNECTION)));
    let payload = raised(&error, failure);
    assert_eq!(
        object_field(&payload, "type"),
        Some(&json(r#""APIConnectionError""#))
    );
    assert_eq!(object_field(&payload, "original"), None);
    assert_eq!(object_field(&payload, "generated_content"), None);
    assert_eq!(object_field(&payload, "is_pre_first_chunk"), None);
}

#[test]
fn a_fallback_without_a_cause_keeps_its_stream_state() {
    let (error, _) = fallback(SERVER, "hi", false, None);
    let payload = raised(&error, TextFailure::default());
    assert_eq!(object_field(&payload, "original"), None);
    assert_eq!(
        object_field(&payload, "generated_content"),
        Some(&json(r#""hi""#))
    );
}

#[rstest]
#[case::number(
    BAD_REQUEST,
    Some(r#"{"message":"max_tokens too large","code":400}"#),
    r#"{"message":"max_tokens too large","code":400}"#
)]
#[case::literal_tag(
    BAD_REQUEST,
    Some(r#"{"code":"\u0000sse-json:400"}"#),
    r#"{"code":"\u0000sse-json:400"}"#
)]
#[case::server(
    SERVER,
    Some(r#"{"code":"server_error","param":null}"#),
    r#"{"code":"server_error","param":null}"#
)]
#[case::absent(
    BAD_REQUEST,
    None,
    r#"{"type":"invalid_request_error","message":"max_tokens too large"}"#
)]
#[case::not_forwarded(CONNECTION, Some(r#"{"code":503}"#), "null")]
#[case::sent_null(SERVER, Some("null"), "null")]
fn provider_bodies_reach_the_exceptions_litellm_hands_them(
    #[case] raised_as: &str,
    #[case] sent: Option<&str>,
    #[case] body: &str,
) {
    let failure = TextFailure {
        cause: None,
        body: sent.map(json),
    };
    let payload = raised(&RouterError::from(class(raised_as)), failure);
    assert_eq!(object_field(&payload, "body"), Some(&json(body)));
}

#[rstest]
#[case::error_member(r#"{"error":{"code":400}}"#, Some(r#"{"code":400}"#))]
#[case::null_error_member(r#"{"error":null}"#, Some("null"))]
#[case::whole_object(r#"{"message":"rejected"}"#, Some(r#"{"message":"rejected"}"#))]
#[case::text(r#""rejected""#, Some(r#""rejected""#))]
#[case::sent_null("null", Some("null"))]
#[case::unparsed("", None)]
fn status_errors_answer_the_sdk_body(#[case] sent: &str, #[case] body: Option<&str>) {
    let answer = serde_json::from_str(sent).unwrap_or(Json::Null);
    let failure = TextFailure::answered(sent.as_bytes(), answer);
    assert_eq!(failure.body, body.map(json));
    assert_eq!(failure.cause, None);
}

#[test]
fn provider_bodies_are_redacted_at_every_depth() {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let secret = "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789";
    let sent = json(&format!(
        r#"{{"message":"Rate limit reached","code":429,"detail":{{"api_key":"{secret}","keys":["{secret}"]}}}}"#
    ));
    let body = masked(sent, &redactor);
    let detail = object_field(&body, "detail").unwrap();
    assert_eq!(
        object_field(&body, "message"),
        Some(&json(r#""Rate limit reached""#))
    );
    assert_eq!(object_field(&body, "code"), Some(&json("429")));
    assert!(!serde_json::to_string(detail).unwrap().contains(secret));
    assert!(matches!(object_field(detail, "keys"), Some(Json::List(items)) if items.len() == 1));
}

#[rstest]
#[case::session_token("session_token", "opaque-session-77")]
#[case::short_api_key("api_key", "ab12")]
#[case::joined_api_key("apikey", "zz91")]
#[case::access_key("access_key", "q8w7")]
fn sensitive_keys_leave_raised_errors_whole(#[case] key: &str, #[case] value: &str) {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let sent = format!(r#"{{"message":"bad","session":{{"{key}":"{value}","param":"keep-me"}}}}"#);
    let body = masked(json(&sent), &redactor);
    let session = object_field(&body, "session").unwrap();
    assert_eq!(object_field(session, key), Some(&json(r#""REDACTED""#)));
    assert_eq!(object_field(session, "param"), Some(&json(r#""keep-me""#)));
    let failure = TextFailure {
        cause: None,
        body: Some(body),
    };
    let error = stream_error(&RouterError::from(class(BAD_REQUEST)), failure);
    let encoded = serde_json::to_string(&error).unwrap();
    assert!(encoded.contains("keep-me"), "{encoded}");
    assert!(!encoded.contains(value), "{encoded}");
    assert!(!format!("{error:?}").contains(value));
}

struct Scripted(VecDeque<Result<Option<Json>, RouterError>>);

#[async_trait]
impl RouterStream for Scripted {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        self.0.pop_front().unwrap_or(Ok(None))
    }

    async fn close(&mut self) {}

    fn hidden_params(&self) -> JsonObject {
        JsonObject::new()
    }
}

fn text_source(reads: Vec<Result<Option<Json>, RouterError>>) -> TextSource {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    TextSource(Box::new(Scripted(VecDeque::from(reads))), redactor)
}

fn frame(failure: &str) -> Json {
    json(&format!(r#"{{"{TEXT_FAILURE}":{failure}}}"#))
}

fn error_of(outcome: Result<Option<Json>, Box<super::StreamError>>) -> Json {
    json(&serde_json::to_string(&outcome.unwrap_err()).unwrap())
}

#[tokio::test]
async fn a_failure_frame_reaches_the_error_after_it() {
    let reads = vec![
        Ok(Some(Json::Text(String::from(r#"{"id":"chunk"}"#)))),
        Ok(Some(json(
            r#"{"_router_text_finish_usage":{"total_tokens":12}}"#,
        ))),
        Ok(Some(frame(
            r#"{"cause":null,"body":{"code":400,"param":"max_tokens"}}"#,
        ))),
        Err(RouterError::from(class(BAD_REQUEST))),
    ];
    let mut source = text_source(reads);
    assert_eq!(
        source.next().await.unwrap(),
        Some(json(r#"{"id":"chunk"}"#))
    );
    let usage = source.next().await.unwrap().unwrap();
    assert!(object_field(&usage, "_router_text_finish_usage").is_some());
    let payload = error_of(source.next().await);
    assert_eq!(
        object_field(&payload, "type"),
        Some(&json(r#""BadRequestError""#))
    );
    let body = object_field(&payload, "body").unwrap();
    assert_eq!(body, &json(r#"{"code":400,"param":"max_tokens"}"#));
    assert_eq!(source.next().await.unwrap(), None);
}

#[rstest]
#[case::missing_error(
    Ok(Some(frame(r#"{"cause":null,"body":null}"#))),
    Ok(None),
    "a failure frame came without its error"
)]
#[case::unreadable_frame(Ok(Some(frame(r#"{"cause":7}"#))), Ok(None), "invalid type")]
#[case::unreadable_chunk(Ok(Some(Json::Text(String::from("{")))), Ok(None), "EOF")]
#[tokio::test]
async fn broken_text_reads_raise(
    #[case] first: Result<Option<Json>, RouterError>,
    #[case] second: Result<Option<Json>, RouterError>,
    #[case] message: &str,
) {
    let mut source = text_source(vec![first, second]);
    let payload = error_of(source.next().await);
    let Some(Json::Text(text)) = object_field(&payload, "message") else {
        panic!("the raised error has no message")
    };
    assert!(text.contains(message), "{text}");
}

#[rstest]
#[case::sent_null(r#"{"cause":null,"body":null}"#, None)]
#[case::never_sent(r#"{"cause":null}"#, Some(r#""server_error""#))]
#[tokio::test]
async fn a_failure_frame_keeps_a_sent_null_body(#[case] failure: &str, #[case] code: Option<&str>) {
    let reads = vec![
        Ok(Some(frame(failure))),
        Err(RouterError::from(class(SERVER))),
    ];
    let mut source = text_source(reads);
    let payload = error_of(source.next().await);
    let body = object_field(&payload, "body").unwrap();
    assert_eq!(*body == Json::Null, code.is_none());
    assert_eq!(object_field(body, "code"), code.map(json).as_ref());
}

#[tokio::test]
async fn a_bare_router_error_keeps_its_own_body() {
    let mut source = text_source(vec![Err(RouterError::from(class(SERVER)))]);
    let payload = error_of(source.next().await);
    let body = object_field(&payload, "body").unwrap();
    assert_eq!(object_field(body, "code"), Some(&json(r#""server_error""#)));
}

struct ChatFallback {
    delivered: bool,
    closed: Arc<AtomicUsize>,
}

#[async_trait]
impl RouterStream for ChatFallback {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        if self.delivered {
            return pending().await;
        }
        self.delivered = true;
        Ok(Some(Json::Text(String::from("reply"))))
    }

    async fn close(&mut self) {
        self.closed.fetch_add(1, Ordering::SeqCst);
    }

    fn hidden_params(&self) -> JsonObject {
        let deployment = if self.delivered { "second" } else { "first" };
        JsonObject::from([(String::from("model_id"), Json::Text(deployment.to_owned()))])
    }
}

#[tokio::test]
async fn stream_close_interrupts_chat_read_and_keeps_last_hidden_params() {
    let closed = Arc::new(AtomicUsize::new(0));
    let source = ChatFallback {
        delivered: false,
        closed: Arc::clone(&closed),
    };
    let stream = NativeRouterChatStream::from(ChatSource::Async(Box::new(source)));
    assert_eq!(stream.hidden_params().unwrap(), r#"{"model_id":"first"}"#);
    let response = next_json(&stream.source, &stream.hidden, &stream.cancel)
        .await
        .unwrap();
    assert_eq!(response, Some(Json::Text(String::from("reply"))));
    let mut stalled = pin!(next_json(&stream.source, &stream.hidden, &stream.cancel));
    assert!(stalled.as_mut().now_or_never().is_none());
    assert_eq!(stream.hidden_params().unwrap(), r#"{"model_id":"second"}"#);
    let mut closing = pin!(close_chat(&stream.source, &stream.cancel));
    assert!(closing.as_mut().now_or_never().is_none());
    assert_eq!(stalled.as_mut().now_or_never().unwrap().unwrap(), None);
    closing.as_mut().now_or_never().unwrap();
    close_chat(&stream.source, &stream.cancel).await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    assert_eq!(stream.hidden_params().unwrap(), r#"{"model_id":"second"}"#);
    assert_eq!(
        next_json(&stream.source, &stream.hidden, &stream.cancel)
            .await
            .unwrap(),
        None
    );
}
