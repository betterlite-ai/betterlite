use std::io;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::routing::any;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use http::StatusCode;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::sleep;

use super::super::ReplyBody;

const JSON_BODY: &[u8] = br#"{"id":"resp-1","ok":true}"#;
const SSE_BODY: &[u8] = b"data: one\n\ndata: two\n\n";
const SSE_ERROR_BODY: &[u8] = b"data: boom\n\n";
const ERROR_BODY: &[u8] = br#"{"error":{"message":"bad upstream"}}"#;
const USAGE_HEADERS: &[(&str, &str)] = &[
    ("content-type", "application/json"),
    ("x-upstream", "usage"),
    ("x-litellm-response-cost", "0.0025"),
    ("x-litellm-total-tokens", "7"),
];
const USAGE_TEXT_HEADERS: &[(&str, &str)] = &[
    ("content-type", "text/plain"),
    ("x-upstream", "usage-text"),
    ("x-litellm-response-cost", "0.0035"),
    ("x-litellm-total-tokens", "9"),
];
const CALL_ID_HEADERS: &[(&str, &str)] = &[
    ("content-type", "application/json"),
    ("x-litellm-call-id", "upstream-call"),
];
const SSE_ERROR_HEADERS: &[(&str, &str)] = &[
    ("content-type", "text/event-stream"),
    ("x-upstream", "sse-error"),
    ("x-litellm-response-cost", "0.004"),
    ("x-litellm-total-tokens", "11"),
];
const ERROR_JSON_HEADERS: &[(&str, &str)] = &[
    ("content-type", "application/json"),
    ("x-upstream", "err"),
    ("x-litellm-call-id", "upstream-call"),
];

fn reply(status: u16, headers: &[(&str, &str)], body: &[u8]) -> http::Response<Body> {
    let mut builder =
        http::Response::builder().status(StatusCode::from_u16(status).expect("status"));
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::from(body.to_vec())).expect("a response")
}

async fn json_route() -> http::Response<Body> {
    reply(
        200,
        &[("content-type", "application/json"), ("x-upstream", "yes")],
        JSON_BODY,
    )
}

async fn usage_route() -> http::Response<Body> {
    reply(200, USAGE_HEADERS, JSON_BODY)
}

async fn usage_text_route() -> http::Response<Body> {
    reply(200, USAGE_TEXT_HEADERS, b"usage relay")
}

async fn json_call_route() -> http::Response<Body> {
    reply(200, CALL_ID_HEADERS, JSON_BODY)
}

// drain the body and pause, so the abort closes with a FIN and the reply reaches the client first
async fn sse_broken_route(_body: Bytes) -> http::Response<Body> {
    let first = stream::iter([Ok::<Bytes, io::Error>(Bytes::from_static(b"data: one\n\n"))]);
    let broken = stream::once(async {
        sleep(Duration::from_millis(100)).await;
        Err::<Bytes, io::Error>(io::Error::other("broken stream"))
    });
    http::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("x-upstream", "broken")
        .body(Body::from_stream(first.chain(broken)))
        .expect("a response")
}

async fn sse_route() -> http::Response<Body> {
    reply(
        200,
        &[("content-type", "text/event-stream"), ("x-upstream", "sse")],
        SSE_BODY,
    )
}

async fn sse_error_route() -> http::Response<Body> {
    reply(500, SSE_ERROR_HEADERS, SSE_ERROR_BODY)
}

async fn plain_route() -> http::Response<Body> {
    reply(
        200,
        &[("content-type", "text/plain"), ("x-upstream", "text")],
        b"hello relay",
    )
}

async fn created_route() -> http::Response<Body> {
    reply(201, &[("content-type", "text/plain")], b"made")
}

async fn error_json_route() -> http::Response<Body> {
    reply(400, ERROR_JSON_HEADERS, ERROR_BODY)
}

async fn error_scalar_route() -> http::Response<Body> {
    reply(400, &[("content-type", "application/json")], b"\"oops\"")
}

async fn not_json_route() -> http::Response<Body> {
    reply(200, &[("content-type", "application/json")], b"not json")
}

async fn empty_route() -> http::Response<Body> {
    reply(200, &[("content-type", "application/json")], b"")
}

pub(super) async fn upstream() -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let address = listener.local_addr().expect("an address");
    let application = Router::new()
        .route("/json", any(json_route))
        .route("/json-call", any(json_call_route))
        .route("/usage", any(usage_route))
        .route("/usage-text", any(usage_text_route))
        .route("/sse", any(sse_route))
        .route("/sse-broken", any(sse_broken_route))
        .route("/sse-error", any(sse_error_route))
        .route("/plain", any(plain_route))
        .route("/created", any(created_route))
        .route("/error-json", any(error_json_route))
        .route("/error-scalar", any(error_scalar_route))
        .route("/not-json", any(not_json_route))
        .route("/empty", any(empty_route));
    let mut server = JoinSet::new();
    server.spawn(async move { axum::serve(listener, application).await.expect("a server") });
    (format!("http://{address}"), server)
}

pub(super) async fn collect(body: ReplyBody) -> Vec<u8> {
    match body {
        ReplyBody::Bytes(bytes) => bytes.to_vec(),
        ReplyBody::Stream(mut stream) => {
            let mut collected = Vec::new();
            while let Some(item) = stream.next().await {
                collected.extend(item.expect("a streamed chunk"));
            }
            collected
        }
    }
}

pub(super) async fn collect_failure(body: ReplyBody) -> (Vec<u8>, String) {
    let ReplyBody::Stream(mut stream) = body else {
        panic!("the reply should be a stream");
    };
    let mut collected = Vec::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(bytes) => collected.extend(bytes),
            Err(error) => return (collected, error.to_string()),
        }
    }
    panic!("the stream should have failed");
}
