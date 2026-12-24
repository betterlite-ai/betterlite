use std::time::Duration;

use betterlite_models::decisions::Json;
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Number;

use super::USER;
use super::support::{Harness, dig, json, request};
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::target::CallTarget as _;

const CHUNK: &str = "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

fn upstream_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-ratelimit-remaining-requests"),
        HeaderValue::from_static("99"),
    );
    headers.insert(
        HeaderName::from_static("x-request-id"),
        HeaderValue::from_static("req-1"),
    );
    headers
}

// process_response_headers: the OpenAI rate limit header bare and prefixed, every other header prefixed
fn processed_headers() -> Json {
    json(
        r#"{"x-ratelimit-remaining-requests":"99","llm_provider-x-ratelimit-remaining-requests":"99","llm_provider-x-request-id":"req-1"}"#,
    )
}

#[tokio::test]
async fn a_response_carries_the_provider_headers_and_the_call_time() {
    let harness = Harness::new();
    harness
        .chat
        .answers_with(upstream_headers(), Duration::from_millis(250));
    let target = harness.target();
    let call = request(&format!(r#"{{"model":"gpt-4o","messages":[{USER}]}}"#));
    let outcome = target.call(call, None).await.unwrap();
    let CallOutcome::Response(answer) = &outcome else {
        panic!("a plain call answers a response");
    };
    assert_eq!(
        dig(answer, &["_hidden_params", "additional_headers"]),
        Some(&processed_headers())
    );
    let millis = Number::from_f64(250.0_f64).unwrap();
    assert_eq!(
        dig(answer, &["_hidden_params", "_response_ms"]),
        Some(&Json::Number(millis))
    );
    assert_eq!(
        dig(answer, &["id"]),
        Some(&Json::Text(String::from("chatcmpl-1")))
    );
}

#[tokio::test]
async fn a_response_without_provider_headers_carries_an_empty_map() {
    let harness = Harness::new();
    let target = harness.target();
    let call = request(&format!(r#"{{"model":"gpt-4o","messages":[{USER}]}}"#));
    let outcome = target.call(call, None).await.unwrap();
    let CallOutcome::Response(answer) = &outcome else {
        panic!("a plain call answers a response");
    };
    assert_eq!(
        dig(answer, &["_hidden_params", "additional_headers"]),
        Some(&json("{}"))
    );
    let millis = Number::from_f64(0.0_f64).unwrap();
    assert_eq!(
        dig(answer, &["_hidden_params", "_response_ms"]),
        Some(&Json::Number(millis))
    );
}

#[tokio::test]
async fn a_stream_carries_the_provider_headers() {
    let harness = Harness::new();
    harness
        .chat
        .answers_with(upstream_headers(), Duration::from_millis(250));
    harness.chat.streams(&[CHUNK, "data: [DONE]\n\n"]);
    let target = harness.target();
    let call = request(&format!(
        r#"{{"model":"gpt-4o","messages":[{USER}],"stream":true}}"#
    ));
    let outcome = target.call(call, None).await.unwrap();
    let CallOutcome::ChatStream(stream) = outcome else {
        panic!("a streaming call answers a chat stream");
    };
    assert_eq!(Json::Object(stream.additional_headers), processed_headers());
    let Json::List(chunks) = &stream.model_response else {
        panic!("the stream holds its chunks");
    };
    assert_eq!(chunks.len(), 1);
}
