#![cfg(test)]

use tokio::sync::OnceCell;

use betterlite_core::api::speech_call::error::SpeechCallError;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::vertex::{VertexChatFailure, VertexRejection};
use http::{HeaderMap, HeaderValue};
use indexmap::IndexMap;

use super::{chat_request, mapped};

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

#[test]
fn gemini_provider_failure_keeps_status_body_and_headers() {
    let mut received = HeaderMap::new();
    received.insert("x-request-id", HeaderValue::from_static("req-1"));
    let headers = OnceCell::new();
    let failure = VertexChatFailure::Provider {
        status: 429,
        headers: Box::new(received),
        body: b"quota".to_vec(),
    };
    let error = mapped(failure, &headers);
    let SpeechCallError::Provider {
        status, message, ..
    } = error
    else {
        panic!("expected a provider failure, got {error:?}");
    };
    assert_eq!((status, message.as_str()), (429, "quota"));
    assert_eq!(headers.get().unwrap().get("x-request-id"), Some("req-1"));
}

#[test]
fn gemini_provider_body_must_be_utf8() {
    let failure = VertexChatFailure::Provider {
        status: 500,
        headers: Box::new(HeaderMap::new()),
        body: vec![0xff, 0xfe],
    };
    let error = mapped(failure, &OnceCell::new());
    assert!(matches!(error, SpeechCallError::Internal { .. }));
}

#[test]
fn gemini_rejection_keeps_its_status() {
    let failure = VertexChatFailure::Rejected {
        status: 403,
        kind: VertexRejection::Credentials,
        message: "no credentials".to_owned(),
    };
    let error = mapped(failure, &OnceCell::new());
    let SpeechCallError::Provider {
        status, message, ..
    } = error
    else {
        panic!("expected a provider failure, got {error:?}");
    };
    assert_eq!((status, message.as_str()), (403, "no credentials"));
}

#[test]
fn gemini_timeout_answers_request_timeout() {
    let error = mapped(VertexChatFailure::Timeout, &OnceCell::new());
    assert!(matches!(
        error,
        SpeechCallError::Provider { status: 408, .. }
    ));
}

#[test]
fn gemini_transport_failure_is_a_connection_error() {
    let source = TransportError::Rejected(HttpError::Required {
        field_name: "url".to_owned(),
    });
    let error = mapped(VertexChatFailure::Transport { source }, &OnceCell::new());
    assert!(matches!(
        error,
        SpeechCallError::Sdk {
            class: "APIConnectionError",
            ..
        }
    ));
}

#[test]
fn gemini_encode_and_unsupported_stay_internal() {
    let source = serde_json::from_str::<u8>("x").unwrap_err();
    let encode = mapped(VertexChatFailure::Encode { source }, &OnceCell::new());
    assert!(matches!(encode, SpeechCallError::Internal { .. }));
    let unsupported = VertexChatFailure::Unsupported { operation: "chat" };
    let error = mapped(unsupported, &OnceCell::new());
    assert!(matches!(error, SpeechCallError::Internal { .. }));
}

#[test]
fn gemini_chat_request_keeps_only_the_projected_fields() {
    let message = IndexMap::from([
        ("role".to_owned(), text("user")),
        ("content".to_owned(), text("hello")),
    ]);
    let kwargs = IndexMap::from([
        ("model".to_owned(), text("gemini-2.5-flash-preview-tts")),
        (
            "messages".to_owned(),
            Json::List(vec![Json::Object(message)]),
        ),
        ("modalities".to_owned(), Json::List(vec![text("audio")])),
        ("force_timeout".to_owned(), Json::Bool(true)),
        ("custom_llm_provider".to_owned(), text("vertex_ai_beta")),
    ]);
    let request = chat_request(&kwargs).unwrap();
    assert_eq!(
        request.model.as_deref(),
        Some("gemini-2.5-flash-preview-tts")
    );
    assert_eq!(request.messages.len(), 1);
    let kept: Vec<&str> = request.passthrough.keys().map(String::as_str).collect();
    assert_eq!(kept, ["modalities"]);
}
