#![cfg(test)]

use crate::prepared::body::headers::validated_wire_headers;
use betterlite_vertex::gemini_http::post::{PostRequest, wire_headers};
use betterlite_vertex::vertex_embedding_call::post::ClientTimeout;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_core::vertex_completion_dispatch::Route;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::{VertexChatAnswer, VertexChatRequest};
use betterlite_openai::openai_base_config::Object;

use super::client;
use super::execution::{composed, dispatch_settings, request, resolution};
use crate::vertex_dispatch::{convert, gemini, partner};

const ANSWER: &str = r#"{"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}}"#;
const CHAT: &str = r#"{"id":"chatcmpl-fixture","object":"chat.completion","created":1,"model":"fixture","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;

fn supplied(model: &str, first: &str, second: &str, auth: &str) -> VertexChatRequest {
    let mut call = request(model, false);
    let source = format!(
        r#"{{"messages":[{{"role":"user","content":"hi"}}],"headers":{{"x-body":"one","x-shared":"body","{first}":"body","ocp-apim-subscription-key":"key-sentinel"}},"extra_headers":{{"x-shared":"extra","x-extra":"two","{second}":"extra","{auth}":"Bearer caller"}}}}"#
    );
    call.request = ChatRequest::parse(source.as_bytes()).expect("the request parses");
    call
}

fn recorded(body: &str) -> (String, Serving) {
    let serving = serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .expect("the recording server");
    let base = format!("http://{}/", serving.address);
    (base, serving)
}

fn wire_parts(captured: &Request) -> (String, Object) {
    let json = serde_json::from_str(&captured.body).expect("the body is JSON");
    (captured.head.clone(), json)
}

fn assert_supplied(head: &str, auth: &[&str]) {
    assert!(head.contains("x-body: one"), "{head}");
    assert!(head.contains("x-shared: extra"), "{head}");
    assert!(head.contains("x-extra: two"), "{head}");
    let values = |name: &str| {
        head.lines()
            .filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name).then(|| value.trim())
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(values("x-trace"), ["body", "extra"]);
    assert_eq!(values("authorization"), auth);
    assert_eq!(values("ocp-apim-subscription-key"), ["key-sentinel"]);
}

fn assert_no_header_keys(body: &Object) {
    assert!(!body.contains_key("header_order"));
    assert!(!body.contains_key("headers"));
    assert!(!body.contains_key("extra_headers"));
}

#[test]
fn gemini_hides_subscription_credentials_on_the_wire() {
    let headers = [(
        String::from("ocp-apim-subscription-key"),
        SecretString::from("key-sentinel"),
    )];
    let defaults = BTreeMap::from([(String::from("x-trace"), SecretString::from("visible"))]);
    let wire = wire_headers(&defaults, &headers).unwrap();
    assert!(!wire.get("x-trace").unwrap().is_sensitive());
    let value = wire.get("ocp-apim-subscription-key").unwrap();
    assert!(value.is_sensitive());
    assert_eq!(value, "key-sentinel");
    assert!(!format!("{wire:?}").contains("key-sentinel"));
}

#[rstest]
#[case::canonical("X-Trace","x-trace","Authorization",&["Bearer caller"], &["Bearer oracle-access-token"])]
#[case::lowercase("x-trace","X-Trace","authorization",&["Bearer oracle-access-token","Bearer caller"], &["Bearer caller","Bearer oracle-access-token"])]
#[tokio::test]
async fn gemini_and_partner_send_the_extra_headers(
    #[case] first: &str,
    #[case] second: &str,
    #[case] auth: &str,
    #[case] gemini_auth: &[&str],
    #[case] partner_auth: &[&str],
) {
    let runtime = composed();
    let transport = client();
    let (gemini_base, gemini_server) = recorded(ANSWER);
    let gemini_call = supplied("gemini-2.5-flash", first, second, auth);
    let mut gemini_resolution = resolution(Route::Gemini, false);
    gemini_resolution.api_base = Some(gemini_base);
    gemini_resolution.optional_params =
        convert::options(&gemini_call.request).expect("the gemini options encode");
    let gemini_answer = gemini::dispatch(
        &runtime,
        &gemini_call,
        &gemini_resolution,
        &transport,
        &dispatch_settings(),
    )
    .await
    .expect("the gemini call answers");
    assert!(matches!(gemini_answer, VertexChatAnswer::Complete { .. }));
    let (gemini_head, gemini_body) = wire_parts(&gemini_server.finish().expect("the request"));
    assert_supplied(&gemini_head, gemini_auth);
    assert!(gemini_head.contains("content-type: application/json"));
    assert!(gemini_body.contains_key("contents"));
    assert_no_header_keys(&gemini_body);
    let (partner_base, partner_server) = recorded(CHAT);
    let partner_call = supplied("meta/llama-3.3-70b-instruct-maas", first, second, auth);
    let mut partner_resolution = resolution(Route::Partner, false);
    partner_resolution.api_base = Some(partner_base);
    partner_resolution.optional_params =
        convert::options(&partner_call.request).expect("the partner options encode");
    let partner_answer = partner::dispatch(&runtime, &partner_call, partner_resolution, &transport)
        .await
        .expect("the partner call answers");
    assert!(matches!(partner_answer, VertexChatAnswer::Complete { .. }));
    let (partner_head, partner_body) = wire_parts(&partner_server.finish().expect("the request"));
    assert_supplied(&partner_head, partner_auth);
    assert_no_header_keys(&partner_body);
}

#[test]
fn partner_redacts_the_access_token_and_subscription_key() {
    let call = supplied(
        "meta/llama-3.3-70b-instruct-maas",
        "X-Trace",
        "x-trace",
        "Authorization",
    );
    let entries = call.request.supplied_header_entries().unwrap();
    let token = SecretString::from("token-sentinel");
    let headers = validated_wire_headers(&token, &entries).unwrap();
    let auth = headers.get("authorization").unwrap();
    let subscription = headers.get("ocp-apim-subscription-key").unwrap();
    assert_eq!(auth, "Bearer token-sentinel");
    assert_eq!(subscription, "key-sentinel");
    assert!(auth.is_sensitive() && subscription.is_sensitive());
    assert!(!format!("{headers:?}").contains("sentinel"));
}

#[tokio::test]
async fn gemini_stream_transport_keeps_the_caller_order() {
    let (base, server) = recorded(ANSWER);
    let entries = vec![
        (String::from("x-trace"), SecretString::from("first")),
        (String::from("X-Trace"), SecretString::from("second")),
    ];
    let supplied_client = gemini::supplied_client(&client(), Duration::from_secs(5), entries);
    let headers = BTreeMap::new();
    let opened = supplied_client
        .transport
        .open(PostRequest {
            url: &base,
            headers: &headers,
            body: b"{}",
            timeout: ClientTimeout::HandlerDefault,
        })
        .await
        .unwrap();
    assert_eq!(opened.status, 200);
    let sent = server.finish().unwrap();
    let traces: Vec<_> = sent
        .head
        .lines()
        .filter_map(|line| line.strip_prefix("x-trace: "))
        .collect();
    assert_eq!(traces, ["first", "second"]);
}
