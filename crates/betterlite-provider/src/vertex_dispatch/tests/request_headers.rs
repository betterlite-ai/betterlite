#![cfg(test)]

use crate::prepared::body::headers::validated_wire_headers;
use betterlite_vertex::gemini_http::post::{PostRequest, wire_headers};
use betterlite_vertex::vertex_embedding_call::post::ClientTimeout;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;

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

fn header_values<'head>(head: &'head str, name: &str) -> Vec<&'head str> {
    head.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
        .collect()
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

#[tokio::test]
async fn partner_stream_drops_caller_authorization_and_sends_both_trace_values() {
    let runtime = composed();
    let transport = client();
    let wire = r#"{"choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":"stop"}]}"#;
    let stream = format!("data: {wire}\n\ndata: [DONE]\n\n");
    let serving = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &stream),
        Duration::ZERO,
    )
    .expect("the streaming server");
    let base = format!("http://{}/", serving.address);
    let mut call = request("meta/llama-3.3-70b-instruct-maas", true);
    let source = r#"{"messages":[{"role":"user","content":"hi"}],"stream":true,"headers":{"x-body":"one","x-shared":"body","X-Trace":"body","Authorization":"Bearer caller-head","ocp-apim-subscription-key":"key-sentinel"},"extra_headers":{"x-shared":"extra","x-extra":"two","x-trace":"extra","authorization":"Bearer caller-extra"}}"#;
    call.request = ChatRequest::parse(source.as_bytes()).expect("the streaming request parses");
    let mut partner_resolution = resolution(Route::Partner, false);
    partner_resolution.api_base = Some(base);
    partner_resolution.optional_params =
        convert::options(&call.request).expect("the partner options encode");
    let answer = partner::dispatch(&runtime, &call, partner_resolution, &transport)
        .await
        .expect("the partner stream starts");
    assert!(matches!(answer, VertexChatAnswer::Stream { .. }));
    let captured = serving.finish().expect("the request");
    let (head, body) = wire_parts(&captured);
    assert!(
        !head.to_ascii_lowercase().contains("bearer caller"),
        "{head}"
    );
    assert_eq!(
        header_values(&head, "authorization"),
        ["Bearer oracle-access-token"]
    );
    let mut traces = header_values(&head, "x-trace");
    traces.sort_unstable();
    assert_eq!(traces, ["body", "extra"]);
    assert_eq!(header_values(&head, "x-body"), ["one"]);
    assert_eq!(header_values(&head, "x-shared"), ["extra"]);
    assert_eq!(header_values(&head, "x-extra"), ["two"]);
    assert_eq!(
        header_values(&head, "ocp-apim-subscription-key"),
        ["key-sentinel"]
    );
    assert_no_header_keys(&body);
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

fn cacheable_body() -> String {
    let text = "word ".repeat(1500);
    let headers = r#""headers":{"x-cache-body":"one"},"extra_headers":{"x-cache-extra":"two"}"#;
    format!(
        r#"{{"messages":[{{"role":"user","content":[{{"type":"text","text":"{text}","cache_control":{{"type":"ephemeral"}}}}]}}],{headers}}}"#
    )
}

async fn buffered_request(stream: &mut TcpStream) -> Request {
    let mut raw_head = Vec::new();
    let mut byte = [0_u8; 1];
    while !raw_head.ends_with(b"\r\n\r\n") {
        stream
            .read_exact(&mut byte)
            .await
            .expect("the request head");
        raw_head.extend_from_slice(&byte);
    }
    let head = String::from_utf8(raw_head).expect("a UTF-8 request head");
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().expect("a content length"))
        })
        .unwrap_or(0);
    let mut raw_body = vec![0_u8; length];
    stream
        .read_exact(&mut raw_body)
        .await
        .expect("the request body");
    let line = head.lines().next().unwrap_or_default().to_owned();
    Request {
        line,
        head,
        body: String::from_utf8(raw_body).expect("a UTF-8 request body"),
    }
}

async fn serving_batch<const N: usize>(answers: [Vec<u8>; N]) -> (String, JoinSet<Vec<Request>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let address = listener.local_addr().expect("an address");
    let mut server = JoinSet::new();
    server.spawn(async move {
        let mut seen = Vec::with_capacity(N);
        for answer in answers {
            let (mut stream, _peer) = listener.accept().await.expect("a connection");
            let request = buffered_request(&mut stream).await;
            stream.write_all(&answer).await.expect("the answer");
            seen.push(request);
        }
        seen
    });
    (format!("http://{address}/"), server)
}

fn assert_cached_chat_requests(seen: &[Request]) {
    assert_eq!(seen.len(), 3);
    assert!(
        seen[0]
            .line
            .starts_with("GET /v1/projects/oracle-project/locations/us-central1/cachedContents "),
        "{}",
        seen[0].line
    );
    assert!(
        seen[1]
            .line
            .starts_with("POST /v1/projects/oracle-project/locations/us-central1/cachedContents "),
        "{}",
        seen[1].line
    );
    assert!(seen[2].line.starts_with("POST "), "{}", seen[2].line);
    assert!(
        seen[2].line.contains("gemini-2.5-flash:generateContent"),
        "{}",
        seen[2].line
    );
    for request in seen {
        assert_eq!(header_values(&request.head, "x-cache-body"), ["one"]);
        assert_eq!(header_values(&request.head, "x-cache-extra"), ["two"]);
        assert_eq!(
            header_values(&request.head, "authorization"),
            ["Bearer oracle-access-token"]
        );
    }
    let completion: Object = serde_json::from_str(&seen[2].body).expect("the completion body");
    assert!(completion.contains_key("cachedContent"));
    assert_no_header_keys(&completion);
}

#[tokio::test]
async fn gemini_cacheable_chat_forwards_caller_headers_to_cache_and_completion() {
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
