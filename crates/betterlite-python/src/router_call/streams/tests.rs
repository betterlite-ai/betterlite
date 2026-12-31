#![cfg(test)]

use std::future::pending;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_logging::payload::response::object_field;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_sdk::router_completion::types::{RouterError, RouterStream};
use futures_util::FutureExt as _;
use rstest::rstest;

use super::{ChatSource, NativeRouterChatStream, close_chat, next_json};
use super::{carry_cause, sse_code, stream_error};

const SERVER: &str = r#"{"family":"internal_server","message":"The server had an error processing your request.","model":"gpt-4o","provider":"openai","body_code":"server_error"}"#;
const CONNECTION: &str = r#"{"family":"api_connection","message":"provider failed","model":"gpt-4o","provider":"openai"}"#;

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn raised(error: &RouterError) -> Json {
    json(&serde_json::to_string(&stream_error(error)).unwrap())
}

fn fallback(cause: &str, partial: &str, first: bool) -> RouterError {
    let class: ErrorClass = serde_json::from_str(cause).unwrap();
    let caught = mid_stream_failure(class, partial.to_owned(), first, "gpt-4o", Some("openai"));
    RouterError::from(carry_cause(caught))
}

#[rstest]
#[case::server_error_before_any_chunk(
    SERVER,
    "",
    true,
    "InternalServerError",
    r#"{"type":"internal_server_error","code":"server_error","message":"The server had an error processing your request."}"#
)]
#[case::connection_error_after_a_chunk(CONNECTION, "hi", false, "APIConnectionError", "null")]
fn fallback_payload_carries_the_mapped_cause(
    #[case] cause: &str,
    #[case] partial: &str,
    #[case] first: bool,
    #[case] kind: &str,
    #[case] body: &str,
) {
    let payload = raised(&fallback(cause, partial, first));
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
    let mut error = fallback(SERVER, "hi", false);
    error.original = Some(Box::new(serde_json::from_str(CONNECTION).unwrap()));
    let payload = raised(&error);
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
    let mut error = fallback(SERVER, "hi", false);
    if let ErrorClass::MidStreamFallback(details) = &mut error.class {
        details.context.body_code = None;
    }
    let payload = raised(&error);
    assert_eq!(object_field(&payload, "original"), None);
    assert_eq!(
        object_field(&payload, "generated_content"),
        Some(&json(r#""hi""#))
    );
}

#[rstest]
#[case::number("400", Some("400"))]
#[case::string(r#""400""#, Some(r#""400""#))]
#[case::literal_sse_text(r#""sse:400""#, Some(r#""sse:400""#))]
#[case::object(r#"{"reason":1}"#, Some(r#"{"reason":1}"#))]
#[case::flag("true", Some("true"))]
#[case::null("null", None)]
fn chat_sse_codes_keep_their_json_type(#[case] sent: &str, #[case] code: Option<&str>) {
    let mut class: ErrorClass = serde_json::from_str(SERVER).unwrap();
    if let ErrorClass::InternalServer(context) = &mut class {
        context.body_code = sse_code(Some(json(sent)));
    }
    let payload = raised(&RouterError::from(class));
    let body = object_field(&payload, "body").unwrap();
    assert_eq!(object_field(body, "code"), code.map(json).as_ref());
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
