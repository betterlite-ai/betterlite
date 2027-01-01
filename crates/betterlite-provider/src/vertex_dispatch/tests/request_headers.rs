#![cfg(test)]

use betterlite_vertex::gemini_http::headers::request_headers;
use betterlite_vertex::gemini_http::post::{PostRequest, wire_headers};
use betterlite_vertex::vertex_embedding_call::post::ClientTimeout;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::TcpStream;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

use betterlite_core::vertex_completion_dispatch::{Resolution, Route};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::{Request, read_request};
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::{VertexChatAnswer, VertexChatRequest};
use betterlite_openai::openai_base_config::Object;

use super::execution::{composed, dispatch_settings, request, resolution};
use super::{client, snapshot};
use crate::vertex_dispatch::{convert, gemini, partner};

pub(super) const ANSWER: &str = r#"{"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}}"#;
const CHAT: &str = r#"{"id":"chatcmpl-fixture","object":"chat.completion","created":1,"model":"fixture","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;

#[tokio::test]
async fn gemini_dispatch_follows_a_swapped_cost_map() {
    let runtime = composed();
    let transport = client();
    let mut call = request("gemini-live", false);
    call.request = ChatRequest::parse(
        br#"{"messages":[{"role":"system","content":"instructions"},{"role":"user","content":"hi"}]}"#,
    ).unwrap();
    let sends_instruction = async || {
        let (base, server) = recorded(ANSWER);
        let given = call_resolution(&call, Route::Gemini, base);
        let answer = gemini::dispatch(&runtime, &call, &given, &transport, &dispatch_settings())
            .await
            .unwrap();
        assert!(matches!(answer, VertexChatAnswer::Complete { .. }));
        let (_, body) = wire_parts(&server.finish().unwrap());
        body.contains_key("system_instruction")
    };
    assert!(!sends_instruction().await);
    runtime.capabilities.catalog.store(snapshot(
        r#"{"vertex_ai/Gemini-Live":{"supports_system_messages":true}}"#,
    ));
    assert!(sends_instruction().await);
    let canonical = r#"{"vertex_ai/gemini-canonical":{"supports_system_messages":true}}"#;
    runtime.capabilities.catalog.store(snapshot(canonical));
    assert!(!sends_instruction().await);
    let aliased = r#"{"vertex_ai/gemini-canonical":{"supports_system_messages":true,"aliases":["vertex_ai/gemini-live"]}}"#;
    runtime.capabilities.catalog.store(snapshot(aliased));
    assert!(sends_instruction().await);
}

#[tokio::test]
async fn claude_dispatch_follows_a_swapped_cost_map() {
    let runtime = composed();
    let transport = client();
    let call = request("claude-sonnet-4-6", false);
    let response = r#"{"type":"message","id":"msg_test","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}"#;
    let sent_limit = async || {
        let (base, server) = recorded(response);
        let given = call_resolution(&call, Route::Partner, base);
        let answer = partner::dispatch(&runtime, &call, given, &transport)
            .await
            .unwrap();
        assert!(matches!(answer, VertexChatAnswer::Complete { .. }));
        let (_, body) = wire_parts(&server.finish().unwrap());
        body.get("max_tokens").unwrap().as_u64().unwrap()
    };
    assert_eq!(sent_limit().await, 4096);
    let source = r#"{"claude-sonnet-4-6":{"litellm_provider":"vertex_ai","mode":"chat","max_output_tokens":733}}"#;
    runtime.capabilities.catalog.store(snapshot(source));
    assert_eq!(sent_limit().await, 733);
}

fn supplied(model: &str, first: &str, second: &str, auth: &str) -> VertexChatRequest {
    let mut call = request(model, false);
    let source = format!(
        r#"{{"messages":[{{"role":"user","content":"hi"}}],"headers":{{"x-body":"one","x-shared":"body","{first}":"body","ocp-apim-subscription-key":"key-sentinel"}},"extra_headers":{{"x-shared":"extra","x-extra":"two","{second}":"extra","{auth}":"Bearer caller"}}}}"#
    );
    call.request = ChatRequest::parse(source.as_bytes()).expect("the request parses");
    call
}

pub(super) fn recorded(body: &str) -> (String, Serving) {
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

pub(super) fn call_resolution(call: &VertexChatRequest, route: Route, base: String) -> Resolution {
    let mut given = resolution(route, false);
    given.api_base = Some(base);
    given.optional_params = convert::options(&call.request).expect("the options encode");
    given
}

fn header_values<'head>(head: &'head str, name: &str) -> Vec<&'head str> {
    head.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
        .collect()
}

fn streaming_reply() -> Vec<u8> {
    let wire = r#"{"choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":"stop"}]}"#;
    let stream = format!("data: {wire}\n\ndata: [DONE]\n\n");
    reply("200 OK", &[("content-type", "text/event-stream")], &stream)
}

async fn streaming_partner_answer(base: String, source: &str) -> VertexChatAnswer {
    let runtime = composed();
    let transport = client();
    let mut call = request("meta/llama-3.3-70b-instruct-maas", true);
    call.request = ChatRequest::parse(source.as_bytes()).expect("the streaming request parses");
    let partner_resolution = call_resolution(&call, Route::Partner, base);
    partner::dispatch(&runtime, &call, partner_resolution, &transport)
        .await
        .expect("the partner stream starts")
}

fn assert_supplied(head: &str, auth: &[&str]) {
    assert!(head.contains("x-body: one"), "{head}");
    assert!(head.contains("x-shared: extra"), "{head}");
    assert!(head.contains("x-extra: two"), "{head}");
    assert_eq!(header_values(head, "x-trace"), ["body", "extra"]);
    assert_eq!(header_values(head, "authorization"), auth);
    assert_eq!(
        header_values(head, "ocp-apim-subscription-key"),
        ["key-sentinel"]
    );
}

fn assert_no_header_keys(body: &Object) {
    assert!(!body.contains_key("header_order"));
    assert!(!body.contains_key("headers"));
    assert!(!body.contains_key("extra_headers"));
}

#[test]
fn gemini_hides_subscription_credentials_on_the_wire() {
    let headers = [
        (
            String::from("ocp-apim-subscription-key"),
            SecretString::from("key-sentinel"),
        ),
        (
            String::from("x-databricks-token"),
            SecretString::from("databricks-sentinel"),
        ),
        (
            String::from("x-mcp-auth"),
            SecretString::from("mcp-sentinel"),
        ),
    ];
    let defaults = BTreeMap::from([(String::from("x-trace"), SecretString::from("visible"))]);
    let wire = wire_headers(&defaults, &headers).unwrap();
    assert!(!wire.get("x-trace").unwrap().is_sensitive());
    let subscription = wire.get("ocp-apim-subscription-key").unwrap();
    assert!(subscription.is_sensitive());
    assert_eq!(subscription.to_str().unwrap(), "key-sentinel");
    let databricks = wire.get("x-databricks-token").unwrap();
    assert!(databricks.is_sensitive());
    assert_eq!(databricks.to_str().unwrap(), "databricks-sentinel");
    let mcp = wire.get("x-mcp-auth").unwrap();
    assert!(mcp.is_sensitive());
    assert_eq!(mcp.to_str().unwrap(), "mcp-sentinel");
    let printed = format!("{wire:?}");
    assert!(!printed.contains("sentinel"), "{printed}");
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
    let gemini_resolution = call_resolution(&gemini_call, Route::Gemini, gemini_base);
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
    let partner_resolution = call_resolution(&partner_call, Route::Partner, partner_base);
    let partner_answer = partner::dispatch(&runtime, &partner_call, partner_resolution, &transport)
        .await
        .expect("the partner call answers");
    assert!(matches!(partner_answer, VertexChatAnswer::Complete { .. }));
    let (partner_head, partner_body) = wire_parts(&partner_server.finish().expect("the request"));
    assert_supplied(&partner_head, partner_auth);
    assert_no_header_keys(&partner_body);
}

#[rstest]
#[case::upper_body("X-Trace", "x-trace", &["body", "extra"])]
#[case::lower_body("x-trace", "X-Trace", &["extra", "body"])]
#[tokio::test]
async fn partner_stream_drops_authorization_variants_and_sorts_traces_as_deviations(
    #[case] first: &str,
    #[case] second: &str,
    #[case] traces: &[&str],
) {
    let serving = serve(streaming_reply(), Duration::ZERO).expect("the streaming server");
    let base = format!("http://{}/", serving.address);
    let source = format!(
        r#"{{"messages":[{{"role":"user","content":"hi"}}],"stream":true,"headers":{{"x-body":"one","x-shared":"body","{first}":"body","Authorization":"Bearer caller-head","ocp-apim-subscription-key":"key-sentinel"}},"extra_headers":{{"x-shared":"extra","x-extra":"two","{second}":"extra","authorization":"Bearer caller-extra"}}}}"#
    );
    let answer = streaming_partner_answer(base, &source).await;
    assert!(matches!(answer, VertexChatAnswer::Stream { .. }));
    let (head, body) = wire_parts(&serving.finish().expect("the request"));
    assert!(
        !head.to_ascii_lowercase().contains("bearer caller"),
        "{head}"
    );
    assert_eq!(
        header_values(&head, "authorization"),
        ["Bearer oracle-access-token"]
    );
    assert_eq!(header_values(&head, "x-trace").as_slice(), traces);
    assert_eq!(header_values(&head, "x-body"), ["one"]);
    assert_eq!(header_values(&head, "x-shared"), ["extra"]);
    assert_eq!(header_values(&head, "x-extra"), ["two"]);
    assert_eq!(
        header_values(&head, "ocp-apim-subscription-key"),
        ["key-sentinel"]
    );
    assert_no_header_keys(&body);
}

#[tokio::test]
async fn streaming_partner_redacts_credentials_on_cross_origin_redirect() {
    let sink = serve(streaming_reply(), Duration::ZERO).expect("the sink server");
    let location = format!("http://{}/redirected", sink.address);
    let redirect = serve(
        reply(
            "307 Temporary Redirect",
            &[("location", location.as_str())],
            "",
        ),
        Duration::ZERO,
    )
    .expect("the redirect server");
    let base = format!("http://{}/", redirect.address);
    let source = r#"{"messages":[{"role":"user","content":"hi"}],"stream":true,"headers":{"x-body":"one","x-shared":"body","X-Trace":"body","Authorization":"Bearer caller-head","ocp-apim-subscription-key":"key-sentinel","x-databricks-token":"dbx-sentinel","x-mcp-auth":"mcp-sentinel"},"extra_headers":{"x-shared":"extra","x-extra":"two","x-trace":"extra","authorization":"Bearer caller-extra"}}"#;
    let answer = streaming_partner_answer(base, source).await;
    assert!(matches!(answer, VertexChatAnswer::Stream { .. }));
    let first = redirect.finish().expect("the redirect request");
    let second = sink.finish().expect("the redirected request");
    assert_eq!(
        header_values(&first.head, "authorization"),
        ["Bearer oracle-access-token"]
    );
    assert_eq!(
        header_values(&first.head, "ocp-apim-subscription-key"),
        ["key-sentinel"]
    );
    assert_eq!(
        header_values(&first.head, "x-databricks-token"),
        ["dbx-sentinel"]
    );
    assert_eq!(header_values(&first.head, "x-mcp-auth"), ["mcp-sentinel"]);
    assert!(header_values(&second.head, "authorization").is_empty());
    assert!(header_values(&second.head, "ocp-apim-subscription-key").is_empty());
    assert!(header_values(&second.head, "x-databricks-token").is_empty());
    assert!(header_values(&second.head, "x-mcp-auth").is_empty());
    assert_eq!(header_values(&second.head, "x-body"), ["one"]);
    assert_eq!(header_values(&second.head, "x-trace"), ["body", "extra"]);
}

#[tokio::test]
async fn gemini_overridden_default_position_sends_lowercase_first_as_deviation() {
    let runtime = composed();
    let transport = client();
    let (base, server) = recorded(ANSWER);
    let mut call = request("gemini-2.5-flash", false);
    let source = r#"{"messages":[{"role":"user","content":"hi"}],"headers":{"content-type":"lower"},"extra_headers":{"Content-Type":"canonical"}}"#;
    call.request = ChatRequest::parse(source.as_bytes()).expect("the request parses");
    let gemini_resolution = call_resolution(&call, Route::Gemini, base);
    let answer = gemini::dispatch(
        &runtime,
        &call,
        &gemini_resolution,
        &transport,
        &dispatch_settings(),
    )
    .await
    .expect("the gemini call answers");
    assert!(matches!(answer, VertexChatAnswer::Complete { .. }));
    let head = wire_parts(&server.finish().expect("the request")).0;
    assert_eq!(header_values(&head, "content-type"), ["lower", "canonical"]);
}

#[test]
fn gemini_request_headers_sort_mixed_case_spellings_as_deviation() {
    let caller = BTreeMap::from([
        (String::from("X-Trace"), String::from("zulu")),
        (String::from("x-trace"), String::from("alpha")),
    ]);
    let headers = request_headers(None, &caller);
    let supplied: Vec<(String, SecretString)> = Vec::new();
    let wire = wire_headers(&headers, &supplied).unwrap();
    let values: Vec<&str> = wire
        .get_all("x-trace")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, ["zulu", "alpha"]);
}

fn cacheable_body() -> String {
    let text = "word ".repeat(1500);
    let headers = r#""headers":{"x-cache-body":"one","x-trace":"body"},"extra_headers":{"x-cache-extra":"two","X-Trace":"extra"}"#;
    format!(
        r#"{{"messages":[{{"role":"user","content":[{{"type":"text","text":"{text}","cache_control":{{"type":"ephemeral"}}}}]}}],{headers}}}"#
    )
}

const BATCH_TIMEOUT: Duration = Duration::from_secs(10);

fn answer_request(stream: &mut TcpStream, answer: &[u8]) -> Request {
    stream.set_nonblocking(false).expect("a blocking stream");
    stream
        .set_read_timeout(Some(BATCH_TIMEOUT))
        .expect("a read timeout");
    stream
        .set_write_timeout(Some(BATCH_TIMEOUT))
        .expect("a write timeout");
    let request = read_request(stream).expect("the request");
    stream.write_all(answer).expect("the answer");
    request
}

async fn serve_batch<const N: usize>(
    listener: &TcpListener,
    answers: [Vec<u8>; N],
) -> Vec<Request> {
    let mut seen = Vec::with_capacity(N);
    let mut exchange = JoinSet::new();
    for answer in answers {
        let (connection, _peer) = timeout(BATCH_TIMEOUT, listener.accept())
            .await
            .expect("a connection timed out")
            .expect("a connection");
        let mut stream = connection.into_std().expect("a blocking stream");
        exchange.spawn_blocking(move || answer_request(&mut stream, &answer));
        let request = exchange
            .join_next()
            .await
            .expect("the connection task")
            .expect("the request");
        seen.push(request);
    }
    seen
}

async fn serving_batch<const N: usize>(answers: [Vec<u8>; N]) -> (String, JoinSet<Vec<Request>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let address = listener.local_addr().expect("an address");
    let mut server = JoinSet::new();
    server.spawn(async move { serve_batch(&listener, answers).await });
    (format!("http://{address}/"), server)
}

fn assert_line_starts(request: &Request, prefix: &str) {
    assert!(request.line.starts_with(prefix), "{}", request.line);
}

fn assert_forwarded_headers(head: &str, traces: &[&str]) {
    assert_eq!(header_values(head, "x-cache-body"), ["one"]);
    assert_eq!(header_values(head, "x-cache-extra"), ["two"]);
    assert_eq!(header_values(head, "x-trace").as_slice(), traces);
    assert_eq!(
        header_values(head, "authorization"),
        ["Bearer oracle-access-token"]
    );
}

fn assert_cached_chat_requests(seen: &[Request]) {
    assert_eq!(seen.len(), 3);
    let cached_prefix = "/v1/projects/oracle-project/locations/us-central1/cachedContents ";
    assert_line_starts(&seen[0], &format!("GET {cached_prefix}"));
    assert_line_starts(&seen[1], &format!("POST {cached_prefix}"));
    assert_line_starts(&seen[2], "POST ");
    assert!(
        seen[2].line.contains("gemini-2.5-flash:generateContent"),
        "{}",
        seen[2].line
    );
    for request in &seen[..2] {
        assert_forwarded_headers(&request.head, &["extra", "body"]);
    }
    assert_forwarded_headers(&seen[2].head, &["body", "extra"]);
    let completion: Object = serde_json::from_str(&seen[2].body).expect("the completion body");
    assert!(completion.contains_key("cachedContent"));
    assert_no_header_keys(&completion);
}

#[tokio::test]
async fn gemini_cacheable_chat_forwards_caller_headers_with_sorted_cache_traces_as_deviations() {
    let runtime = composed();
    let transport = client();
    let json = &[("content-type", "application/json")];
    let (base, mut server) = serving_batch([
        reply("200 OK", json, r#"{"cachedContents":[]}"#),
        reply("200 OK", json, r#"{"name":"cachedContents/1"}"#),
        reply("200 OK", json, ANSWER),
    ])
    .await;
    let mut call = request("gemini-2.5-flash", false);
    let body = cacheable_body();
    call.request = ChatRequest::parse(body.as_bytes()).expect("the request parses");
    let mut given = resolution(Route::Gemini, false);
    given.api_base = Some(base);
    given.optional_params = convert::options(&call.request).expect("the options encode");
    let answer = gemini::dispatch(&runtime, &call, &given, &transport, &dispatch_settings())
        .await
        .expect("the cached call answers");
    assert!(matches!(answer, VertexChatAnswer::Complete { .. }));
    let seen = timeout(Duration::from_secs(10), server.join_next())
        .await
        .expect("the server finishes")
        .expect("the server task")
        .expect("the requests");
    assert_cached_chat_requests(&seen);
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

pub(super) async fn text_partner() {
    use crate::prepared::tests::text_headers as fixture;
    let runtime = composed();
    let transport = client();
    let (base, server) = recorded(CHAT);
    let mut call = request("meta/llama-3.3-70b-instruct-maas", false);
    fixture::attach_chat(&mut call.request);
    let mapped = call_resolution(&call, Route::Partner, base);
    partner::dispatch(&runtime, &call, mapped, &transport)
        .await
        .unwrap();
    let captured = server.finish().unwrap();
    fixture::clean(captured.body.as_bytes());
    assert_eq!(header_values(&captured.head, "x-trace"), ["visible"]);
    assert_eq!(
        header_values(&captured.head, "cookie"),
        ["credential-sentinel"]
    );
}
