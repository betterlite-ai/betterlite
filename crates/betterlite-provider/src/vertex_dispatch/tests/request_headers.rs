#![cfg(test)]

use std::str::from_utf8;
use std::time::Duration;

use betterlite_core::vertex_completion_dispatch::Route;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::{VertexChatAnswer, VertexChatRequest};
use betterlite_openai::openai_base_config::Object;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::client;
use super::execution::{composed, dispatch_settings, request, resolution};
use crate::vertex_dispatch::{convert, gemini, partner};

const WAIT: Duration = Duration::from_secs(5);
const ANSWER: &str = r#"{"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}}"#;
const CHAT: &str = r#"{"id":"chatcmpl-fixture","object":"chat.completion","created":1,"model":"fixture","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;

fn supplied(model: &str) -> VertexChatRequest {
    let mut call = request(model, false);
    call.request = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two"}}"#,
    )
    .expect("the request parses");
    call
}

fn response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn request_complete(captured: &[u8]) -> bool {
    let Some(head_end) = captured.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let head = from_utf8(&captured[..head_end]).expect("the head is text");
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().expect("the length parses"))
        })
        .unwrap_or_default();
    captured.len() >= head_end.saturating_add(4).saturating_add(length)
}

async fn serve(listener: TcpListener, body: &'static str) -> String {
    let (mut socket, _) = listener.accept().await.expect("the call connects");
    let mut captured = Vec::new();
    let mut buffer = [0_u8; 4096];
    while !request_complete(&captured) {
        let read = socket.read(&mut buffer).await.expect("the request reads");
        assert_ne!(read, 0, "the client finished its request");
        captured.extend_from_slice(&buffer[..read]);
    }
    let reply = response(body);
    socket
        .write_all(reply.as_bytes())
        .await
        .expect("the reply writes");
    String::from_utf8(captured).expect("the request is text")
}

async fn recorded(body: &'static str) -> (String, JoinSet<String>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the recording client binds");
    let address = listener
        .local_addr()
        .expect("the recording client has an address");
    let mut server = JoinSet::new();
    server.spawn(serve(listener, body));
    (format!("http://{address}/"), server)
}

async fn received(mut server: JoinSet<String>) -> String {
    timeout(WAIT, server.join_next())
        .await
        .expect("the recording client answers in time")
        .expect("the recording task stays")
        .expect("the recording task answered")
}

fn wire_parts(wire: &str) -> (String, Object) {
    let (head, body) = wire
        .split_once("\r\n\r\n")
        .expect("the request has a head and a body");
    let json = serde_json::from_str(body).expect("the body is JSON");
    (head.to_ascii_lowercase(), json)
}

fn assert_supplied(head: &str) {
    assert!(head.contains("x-body: one"));
    assert!(head.contains("x-shared: extra"));
    assert!(head.contains("x-extra: two"));
    assert!(head.contains("authorization: bearer oracle-access-token"));
}

fn assert_no_header_keys(body: &Object) {
    assert!(!body.contains_key("headers"));
    assert!(!body.contains_key("extra_headers"));
}

#[tokio::test]
async fn gemini_and_partner_send_the_extra_headers() {
    let runtime = composed();
    let transport = client();
    let (gemini_base, gemini_server) = recorded(ANSWER).await;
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
    let gemini_wire = received(gemini_server).await;
    let (gemini_head, gemini_body) = wire_parts(&gemini_wire);
    assert_supplied(&gemini_head);
    assert!(gemini_head.contains("content-type: application/json"));
    assert!(gemini_body.contains_key("contents"));
    assert_no_header_keys(&gemini_body);
    let (partner_base, partner_server) = recorded(CHAT).await;
    let partner_call = supplied("meta/llama-3.3-70b-instruct-maas");
    let mut partner_resolution = resolution(Route::Partner, false);
    partner_resolution.api_base = Some(partner_base);
    partner_resolution.optional_params =
        convert::options(&partner_call.request).expect("the partner options encode");
    let partner_answer = partner::dispatch(&runtime, &partner_call, partner_resolution, &transport)
        .await
        .expect("the partner call answers");
    assert!(matches!(partner_answer, VertexChatAnswer::Complete { .. }));
    let partner_wire = received(partner_server).await;
    let (partner_head, partner_body) = wire_parts(&partner_wire);
    assert_supplied(&partner_head);
    assert_no_header_keys(&partner_body);
}
