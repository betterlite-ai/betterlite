use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_core::api::messages_native_call::records::CallSettings;
use betterlite_models::decisions::{HiddenParams, Json};
use secrecy::ExposeSecret as _;

use super::support::{
    DEPLOYMENT_MODEL, FakeStream, GROUP, MessagesAnswer, counts, harness, json, lock, object,
    request, text,
};
use super::{anthropic_request, body, call_error, cause_message};
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::{GenericOutcome, GenericStream};
use crate::router_generic::MODEL;
use crate::router_generic::messages_stream::MessagesStream;

#[tokio::test]
async fn generic_attempt_rejects_wrongly_typed_messages_fields() {
    let h = harness();
    let cases = [
        ("messages", json("7"), "the messages argument is not a list"),
        (
            "max_tokens",
            json("1.5"),
            "the max_tokens argument is not an integer",
        ),
        (
            "stop_sequences",
            json("[1]"),
            "the stop_sequences argument is not a list of strings",
        ),
        (
            "stream",
            text("yes"),
            "the stream argument is not a boolean",
        ),
        (
            "temperature",
            text("warm"),
            "the temperature argument is not a number",
        ),
        ("tools", text("x"), "the tools argument is not a list"),
        (
            "api_base",
            json("7"),
            "the api_base argument is not a string",
        ),
        ("api_key", json("7"), "the api_key argument is not a string"),
    ];
    for (field, value, message) in cases {
        let mut request = anthropic_request();
        request.insert(String::from(field), value);
        let error = call_error(h.router.anthropic_messages(request).await);
        assert_eq!(cause_message(error), message);
    }
}

#[tokio::test]
async fn generic_attempt_projects_the_messages_declared_fields() {
    let h = harness();
    let request = request(&[
        ("model", text(GROUP)),
        ("messages", json(r#"[{"role":"user","content":"hi"}]"#)),
        ("max_tokens", json("64")),
        ("stream", Json::Bool(true)),
        ("temperature", json("0.5")),
        ("top_p", json("0.9")),
        ("top_k", json("5")),
        ("stop_sequences", json(r#"["stop"]"#)),
        ("tools", json(r#"[{"name":"lookup"}]"#)),
        ("tool_choice", json(r#"{"type":"auto"}"#)),
        ("system", text("be brief")),
        ("metadata", json(r#"{"user_id":"u1"}"#)),
        ("container", text("c-1")),
        ("thinking", json(r#"{"type":"enabled"}"#)),
        ("api_base", text("https://api.example")),
        ("api_key", text("sk-test")),
        ("client", json(r#"{"base_url":"https://client.example"}"#)),
        ("_litellm_messages_presanitized", Json::Bool(true)),
        ("hud", Json::Bool(true)),
    ]);
    let outcome = h.router.anthropic_messages(request).await.unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"msg_1","type":"message"}"#));
    let inputs = lock(&h.fakes.messages.inputs);
    let input = &inputs[0];
    assert_eq!(input.request.model, DEPLOYMENT_MODEL);
    assert_eq!(
        input.request.messages,
        vec![json(r#"{"role":"user","content":"hi"}"#)]
    );
    assert_eq!(input.request.max_tokens, Some(64));
    assert!(input.request.stream);
    assert_eq!(
        input.request.temperature.map(f64::to_bits),
        Some(0.5_f64.to_bits())
    );
    assert_eq!(
        input.request.top_p.map(f64::to_bits),
        Some(0.9_f64.to_bits())
    );
    assert_eq!(input.request.top_k, Some(5));
    assert_eq!(
        input.request.stop_sequences,
        Some(vec![String::from("stop")])
    );
    assert_eq!(
        input.request.tools,
        Some(vec![json(r#"{"name":"lookup"}"#)])
    );
    assert_eq!(input.request.tool_choice, Some(json(r#"{"type":"auto"}"#)));
    assert_eq!(input.request.system, Some(text("be brief")));
    assert_eq!(input.request.metadata, Some(json(r#"{"user_id":"u1"}"#)));
    assert_eq!(input.request.container, Some(text("c-1")));
    assert_eq!(input.request.thinking, Some(json(r#"{"type":"enabled"}"#)));
    assert_eq!(
        input.request.api_base.as_deref(),
        Some("https://api.example")
    );
    assert_eq!(input.request.custom_llm_provider.as_deref(), Some("openai"));
    let key = input.request.api_key.as_ref().expect("the api key is read");
    assert_eq!(key.expose_secret(), "sk-test");
    assert!(input.request.client.is_none());
    assert!(!input.request.presanitized);
    assert_eq!(input.settings, CallSettings::default());
    let marker = Json::Bool(true);
    assert_eq!(
        input.forwarded.get("_litellm_messages_presanitized"),
        Some(&marker)
    );
    assert_eq!(input.forwarded.get("hud"), Some(&marker));
    assert_eq!(input.forwarded.get(MODEL), None);
    assert_eq!(input.forwarded.get("api_key"), None);
    assert_eq!(input.forwarded.get("client"), None);
}

#[tokio::test]
async fn generic_attempt_defaults_absent_and_null_messages_fields() {
    let h = harness();
    let request = request(&[
        ("model", text(GROUP)),
        ("messages", json(r#"[{"role":"user","content":"hi"}]"#)),
        ("max_tokens", Json::Null),
        ("metadata", Json::Null),
        ("stop_sequences", Json::Null),
        ("stream", Json::Null),
        ("system", Json::Null),
        ("temperature", Json::Null),
        ("thinking", Json::Null),
        ("tool_choice", Json::Null),
        ("tools", Json::Null),
        ("top_k", Json::Null),
        ("top_p", Json::Null),
        ("container", Json::Null),
        ("api_base", Json::Null),
        ("api_key", Json::Null),
    ]);
    let outcome = h.router.anthropic_messages(request).await.unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"msg_1","type":"message"}"#));
    let inputs = lock(&h.fakes.messages.inputs);
    let input = &inputs[0];
    assert!(!input.request.stream);
    assert_eq!(input.request.max_tokens, None);
    assert_eq!(input.request.metadata, None);
    assert_eq!(input.request.stop_sequences, None);
    assert_eq!(input.request.system, None);
    assert_eq!(input.request.temperature, None);
    assert_eq!(input.request.thinking, None);
    assert_eq!(input.request.tool_choice, None);
    assert_eq!(input.request.tools, None);
    assert_eq!(input.request.top_k, None);
    assert_eq!(input.request.top_p, None);
    assert_eq!(input.request.container, None);
    assert_eq!(input.request.api_base, None);
    assert!(input.request.api_key.is_none());
}

#[tokio::test]
async fn generic_attempt_bridges_the_messages_stream() {
    let h = harness();
    *lock(&h.fakes.messages.answer) = MessagesAnswer::Stream(vec![b"aa".to_vec(), b"bb".to_vec()]);
    let outcome = h
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"aa".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"bb".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(stream.hidden_params(), HiddenParams::new());
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(stream.chunks(), None);
    assert_eq!(stream.messages(), None);
    assert_eq!(stream.model(), None);
    stream.close().await;
    assert_eq!(stream.next_chunk().await.unwrap(), None);
}

#[tokio::test]
async fn generic_attempt_closes_the_messages_stream() {
    let h = harness();
    *lock(&h.fakes.messages.answer) = MessagesAnswer::Stream(vec![b"aa".to_vec(), b"bb".to_vec()]);
    let outcome = h
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"aa".to_vec()));
    stream.close().await;
    assert_eq!(stream.next_chunk().await.unwrap(), None);
}

#[tokio::test]
async fn generic_attempt_maps_a_classified_stream_error() {
    let h = harness();
    *lock(&h.fakes.messages.answer) = MessagesAnswer::StreamError(plain_error("the stream broke"));
    let outcome = h
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    let error = stream.next_chunk().await.err().unwrap();
    assert!(cause_message(error).contains("the stream broke"));
}

#[tokio::test]
async fn generic_attempt_returns_a_messages_handler_error() {
    let h = harness();
    *lock(&h.fakes.messages.answer) = MessagesAnswer::Error(plain_error("bad messages"));
    let error = call_error(h.router.anthropic_messages(anthropic_request()).await);
    assert!(cause_message(error).contains("bad messages"));
    assert_eq!(counts(&h.completion, GROUP).fail, 1);
}

#[tokio::test]
async fn generic_attempt_maps_a_messages_none_answer_to_null() {
    let h = harness();
    *lock(&h.fakes.messages.answer) = MessagesAnswer::None;
    let outcome = h
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    assert_eq!(body(outcome), Json::Null);
}

#[test]
fn messages_stream_copies_the_hidden_params() {
    let mut source = FakeStream::default();
    source.hidden = object(&[("model_id", text("primary-dep"))]);
    let stream = MessagesStream::new(Box::new(source));
    assert_eq!(
        stream.hidden_params(),
        object(&[("model_id", text("primary-dep"))])
    );
    assert!(!stream.fallback_headers_adopted);
}

#[test]
fn messages_stream_keeps_the_copied_hidden_params_after_adoption() {
    let mut source = FakeStream::default();
    source.hidden = object(&[("model_id", text("primary-dep"))]);
    let mut stream = MessagesStream::new(Box::new(source));
    let mut fallback = FakeStream::default();
    fallback.hidden = object(&[("model_id", text("fallback-dep"))]);
    stream.source = Box::new(fallback);
    stream.fallback_headers_adopted = true;
    assert_eq!(
        stream.hidden_params(),
        object(&[("model_id", text("primary-dep"))])
    );
    assert!(stream.fallback_headers_adopted);
}

#[test]
fn messages_stream_reads_the_four_source_fields() {
    let mut source = FakeStream::default();
    source.buffered = true;
    source.chunks = Some(vec![json(r#"{"delta":"a"}"#)]);
    source.messages = Some(vec![json(r#"{"role":"assistant"}"#)]);
    source.model = Some(String::from("dep-deepseek"));
    let stream = MessagesStream::new(Box::new(source));
    assert!(stream.has_buffered_provider_output());
    let chunks = vec![json(r#"{"delta":"a"}"#)];
    assert_eq!(stream.chunks(), Some(chunks.as_slice()));
    let messages = vec![json(r#"{"role":"assistant"}"#)];
    assert_eq!(stream.messages(), Some(messages.as_slice()));
    assert_eq!(stream.model(), Some(DEPLOYMENT_MODEL));
}

#[test]
fn messages_stream_reports_none_when_the_source_has_none() {
    let stream = MessagesStream::new(Box::new(FakeStream::default()));
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(stream.chunks(), None);
    assert_eq!(stream.messages(), None);
    assert_eq!(stream.model(), None);
    assert_eq!(stream.hidden_params(), HiddenParams::new());
}

#[tokio::test]
async fn messages_stream_forwards_the_source_chunks() {
    let mut source = FakeStream::default();
    source.items.push_back(b"aa".to_vec());
    source.items.push_back(b"bb".to_vec());
    let closed = Arc::clone(&source.closed);
    let mut stream = MessagesStream::new(Box::new(source));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"aa".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"bb".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    stream.close().await;
    assert!(closed.load(Ordering::SeqCst));
}
