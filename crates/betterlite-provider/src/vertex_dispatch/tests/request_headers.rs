#![cfg(test)]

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

fn supplied(model: &str) -> VertexChatRequest {
    let mut call = request(model, false);
    call.request = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body","X-Trace":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two","x-trace":"extra"}}"#,
    )
    .expect("the request parses");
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

fn wire_parts(captured: Request) -> (String, Object) {
    let json = serde_json::from_str(&captured.body).expect("the body is JSON");
    (captured.head.to_ascii_lowercase(), json)
}

fn assert_supplied(head: &str) {
    assert!(head.contains("x-body: one"), "{head}");
    assert!(head.contains("x-shared: extra"), "{head}");
    assert!(head.contains("x-extra: two"), "{head}");
    assert_eq!(head.matches("x-trace: body").count(), 1, "{head}");
    assert_eq!(head.matches("x-trace: extra").count(), 1, "{head}");
    assert!(
        head.contains("authorization: bearer oracle-access-token"),
        "{head}"
    );
}

fn assert_no_header_keys(body: &Object) {
    assert!(!body.contains_key("headers"));
    assert!(!body.contains_key("extra_headers"));
}

#[tokio::test]
async fn gemini_and_partner_send_the_extra_headers() {
    let runtime = composed();
    let transport = client();
    let (gemini_base, gemini_server) = recorded(ANSWER);
    let gemini_call = supplied("gemini-2.5-flash");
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
    let (gemini_head, gemini_body) = wire_parts(gemini_server.finish().expect("the request"));
    assert_supplied(&gemini_head);
    assert!(gemini_head.contains("content-type: application/json"));
    assert!(gemini_body.contains_key("contents"));
    assert_no_header_keys(&gemini_body);
    let (partner_base, partner_server) = recorded(CHAT);
    let partner_call = supplied("meta/llama-3.3-70b-instruct-maas");
    let mut partner_resolution = resolution(Route::Partner, false);
    partner_resolution.api_base = Some(partner_base);
    partner_resolution.optional_params =
        convert::options(&partner_call.request).expect("the partner options encode");
    let partner_answer =
        partner::dispatch(&runtime, &partner_call, &partner_resolution, &transport)
            .await
            .expect("the partner call answers");
    assert!(matches!(partner_answer, VertexChatAnswer::Complete { .. }));
    let (partner_head, partner_body) = wire_parts(partner_server.finish().expect("the request"));
    assert_supplied(&partner_head);
    assert_no_header_keys(&partner_body);
}
