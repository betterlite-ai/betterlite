#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use http::header::HeaderValue;
use http::{HeaderMap, Method};
use rstest::rstest;
use secrecy::SecretString;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;
use url::Url;

use crate::endpoint::errors::ErrorBody;
use crate::endpoint::route::Route;
use crate::relay::tests::{
    ENDPOINT_MODEL, GATEWAY_KEY, SDK_KEY, TokenPrices, dec, endpoint_with, fixed_prices, gateway,
    gateway_setup, header_text, headers, object, sdk_setup, token_text,
};
use crate::relay::{RelayReply, ReplyBody, ReplyStream, cost_model};
use crate::types::JsonObject;

use super::{
    GatewayRequest, GatewayResponse, GatewaySend, HARNESS_ENDPOINT_TIMEOUT, ProxiedGateway,
    forward, transport_error_type,
};

const USAGE_EVENT: &str =
    r#"{"type":"message_start","message":{"usage":{"input_tokens":11,"output_tokens":1}}}"#;
const DELTA_EVENT: &str = r#"{"type":"message_delta","usage":{"output_tokens":7}}"#;

struct StubResponse {
    status: u16,
    headers: HeaderMap,
    chunks: Vec<Result<Bytes, HttpError>>,
}

struct FakeGateway {
    reply: Mutex<Option<Result<StubResponse, TransportError>>>,
    requests: Mutex<Vec<GatewayRequest>>,
}

impl FakeGateway {
    fn new(status: u16, headers: HeaderMap, chunks: Vec<Result<Bytes, HttpError>>) -> Self {
        Self {
            reply: Mutex::new(Some(Ok(StubResponse {
                status,
                headers,
                chunks,
            }))),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn failing(error: TransportError) -> Self {
        Self {
            reply: Mutex::new(Some(Err(error))),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn into_requests(self) -> Vec<GatewayRequest> {
        self.requests.into_inner().unwrap()
    }
}

#[async_trait]
impl GatewaySend for FakeGateway {
    async fn send(&self, request: GatewayRequest) -> Result<GatewayResponse, TransportError> {
        self.requests.lock().unwrap().push(request);
        let reply = self.reply.lock().unwrap().take().unwrap();
        match reply {
            Ok(stub) => Ok(GatewayResponse {
                status: stub.status,
                headers: stub.headers,
                body: stream::iter(stub.chunks).boxed(),
            }),
            Err(error) => Err(error),
        }
    }
}

fn stream_parts(reply: RelayReply) -> (u16, HeaderMap, ReplyStream) {
    match reply {
        RelayReply::Stream {
            status,
            headers,
            body,
            ..
        } => (status, headers, body),
        RelayReply::Json { .. } => panic!("expected a stream reply"),
    }
}

fn error_parts(reply: RelayReply) -> (u16, ErrorBody) {
    match reply {
        RelayReply::Json {
            status,
            body: ReplyBody::Error(body),
        } => (status, body),
        RelayReply::Json { .. } | RelayReply::Stream { .. } => panic!("expected an error reply"),
    }
}

async fn drain(mut body: ReplyStream) -> Vec<u8> {
    let mut collected = Vec::new();
    while let Some(chunk) = body.next().await {
        collected.extend_from_slice(&chunk.unwrap());
    }
    collected
}

fn data_event(payload: &str) -> Bytes {
    Bytes::from(format!("data: {payload}\n\n"))
}

fn sent_body(request: &GatewayRequest) -> JsonObject {
    serde_json::from_slice(&request.body).unwrap()
}

#[test]
fn the_gateway_request_deadline_is_six_hundred_seconds() {
    assert_eq!(HARNESS_ENDPOINT_TIMEOUT, Duration::from_secs(600));
}

#[rstest]
#[case::messages(Route::Messages, "http://127.0.0.1:4000/v1/messages")]
#[case::chat(Route::Chat, "http://127.0.0.1:4000/v1/chat/completions")]
#[case::responses(Route::Responses, "http://127.0.0.1:4000/v1/responses")]
#[tokio::test]
async fn posts_each_route_to_the_gateway_path(#[case] route: Route, #[case] expected: &str) {
    let endpoint = endpoint_with(gateway_setup(), fixed_prices("0.001"));
    let fake = FakeGateway::new(200, HeaderMap::new(), Vec::new());
    let reply = forward(endpoint, &fake, route, &HeaderMap::new(), object("{}")).await;
    let (status, _headers, body) = stream_parts(reply);
    assert_eq!(status, 200);
    drain(body).await;
    let request = fake.into_requests().pop().unwrap();
    assert_eq!(request.method, Method::POST);
    assert_eq!(request.url.as_str(), expected);
}

#[tokio::test]
async fn keeps_the_body_model_when_the_endpoint_sets_none() {
    let mut setup = gateway_setup();
    setup.model = None;
    let endpoint = endpoint_with(setup, fixed_prices("0.001"));
    let fake = FakeGateway::new(200, HeaderMap::new(), Vec::new());
    let body = object(r#"{"model":"claude-body","max_tokens":7}"#);
    let reply = forward(endpoint, &fake, Route::Messages, &HeaderMap::new(), body).await;
    let (_, _headers, stream) = stream_parts(reply);
    drain(stream).await;
    let request = fake.into_requests().pop().unwrap();
    assert_eq!(
        sent_body(&request),
        object(r#"{"model":"claude-body","max_tokens":7}"#)
    );
}

#[tokio::test]
async fn replaces_the_body_model_when_the_endpoint_sets_one() {
    let endpoint = endpoint_with(gateway_setup(), fixed_prices("0.001"));
    let fake = FakeGateway::new(200, HeaderMap::new(), Vec::new());
    let body = object(r#"{"model":"claude-body","max_tokens":7}"#);
    let reply = forward(endpoint, &fake, Route::Messages, &HeaderMap::new(), body).await;
    let (_, _headers, stream) = stream_parts(reply);
    drain(stream).await;
    let request = fake.into_requests().pop().unwrap();
    assert_eq!(
        sent_body(&request),
        object(&format!(r#"{{"model":"{ENDPOINT_MODEL}","max_tokens":7}}"#))
    );
}

#[tokio::test]
async fn gateway_headers_drop_incoming_credentials_and_add_the_gateway_key() {
    let mut setup = gateway_setup();
    setup.metadata = object(r#"{"team":"alpha"}"#);
    let endpoint = endpoint_with(setup, fixed_prices("0.001"));
    let fake = FakeGateway::new(200, HeaderMap::new(), Vec::new());
    let incoming = headers(&[
        ("authorization", "Bearer cli-token"),
        ("x-api-key", "cli-key"),
        ("x-litellm-trace", "1"),
        ("x-custom", "kept"),
        ("content-type", "application/json"),
        ("host", "127.0.0.1"),
    ]);
    let reply = forward(endpoint, &fake, Route::Messages, &incoming, object("{}")).await;
    let (_, _headers, body) = stream_parts(reply);
    drain(body).await;
    let request = fake.into_requests().pop().unwrap();
    let sent = &request.headers;
    assert_eq!(
        header_text(sent, "authorization"),
        format!("Bearer {GATEWAY_KEY}")
    );
    assert_eq!(header_text(sent, "x-litellm-tags"), "harness,claude_code");
    assert_eq!(header_text(sent, "x-custom"), "kept");
    assert_eq!(header_text(sent, "content-type"), "application/json");
    assert!(!sent.contains_key("x-api-key"));
    assert!(!sent.contains_key("x-litellm-trace"));
    assert!(!sent.contains_key("host"));
    assert!(header_text(sent, "x-litellm-spend-logs-metadata").contains("alpha"));
}

#[tokio::test]
async fn relays_the_status_and_filtered_headers_and_passes_bytes_through() {
    let endpoint = endpoint_with(gateway_setup(), fixed_prices("0.001"));
    let upstream = headers(&[
        ("content-type", "application/json"),
        ("transfer-encoding", "chunked"),
        ("x-upstream", "yes"),
    ]);
    let chunks = vec![Ok(Bytes::from_static(b"ab")), Ok(Bytes::from_static(b"cd"))];
    let fake = FakeGateway::new(201, upstream, chunks);
    let reply = forward(
        endpoint,
        &fake,
        Route::Responses,
        &HeaderMap::new(),
        object("{}"),
    )
    .await;
    let (status, relayed, body) = stream_parts(reply);
    assert_eq!(status, 201);
    assert_eq!(header_text(&relayed, "x-upstream"), "yes");
    assert_eq!(header_text(&relayed, "content-type"), "application/json");
    assert!(!relayed.contains_key("transfer-encoding"));
    assert_eq!(drain(body).await, b"abcd".to_vec());
}

#[tokio::test]
async fn a_transport_failure_returns_502_and_redacts_every_secret() {
    let endpoint = endpoint_with(gateway_setup(), fixed_prices("0.001"));
    let token = token_text(&endpoint);
    let boundary = format!("{GATEWAY_KEY} {SDK_KEY} {token}");
    let fake = FakeGateway::failing(TransportError::MultipartBoundary { boundary });
    let reply = forward(
        endpoint,
        &fake,
        Route::Messages,
        &HeaderMap::new(),
        object("{}"),
    )
    .await;
    let (status, body) = error_parts(reply);
    assert_eq!(status, 502);
    assert_eq!(body.error.error_type, "LocalProtocolError");
    assert_eq!(body.error.message.matches("***").count(), 3);
    assert!(!body.error.message.contains(GATEWAY_KEY));
    assert!(!body.error.message.contains(SDK_KEY));
    assert!(!body.error.message.contains(token.as_str()));
}

#[tokio::test]
async fn an_sse_body_records_the_parser_tokens_once() {
    let endpoint = endpoint_with(gateway_setup(), fixed_prices("0.001"));
    let chunks = vec![Ok(data_event(USAGE_EVENT)), Ok(data_event(DELTA_EVENT))];
    let fake = FakeGateway::new(
        200,
        headers(&[("content-type", "text/event-stream; charset=utf-8")]),
        chunks,
    );
    let reply = forward(
        Arc::clone(&endpoint),
        &fake,
        Route::Messages,
        &HeaderMap::new(),
        object("{}"),
    )
    .await;
    let (_, _headers, body) = stream_parts(reply);
    drain(body).await;
    let usage = endpoint.usage();
    assert_eq!(usage.input_tokens, 11);
    assert_eq!(usage.output_tokens, 7);
    assert_eq!(usage.calls, 1);
}

#[tokio::test]
async fn a_json_body_records_the_usage_it_carries() {
    let endpoint = endpoint_with(gateway_setup(), fixed_prices("0.001"));
    let fake = FakeGateway::new(
        200,
        headers(&[("content-type", "application/json")]),
        vec![Ok(Bytes::from_static(
            br#"{"usage":{"prompt_tokens":3,"completion_tokens":4}}"#,
        ))],
    );
    let reply = forward(
        Arc::clone(&endpoint),
        &fake,
        Route::Chat,
        &HeaderMap::new(),
        object("{}"),
    )
    .await;
    let (_, _headers, stream) = stream_parts(reply);
    drain(stream).await;
    let usage = endpoint.usage();
    assert_eq!(usage.input_tokens, 3);
    assert_eq!(usage.output_tokens, 4);
    assert_eq!(usage.calls, 1);
}

#[tokio::test]
async fn a_non_json_body_records_zero_tokens() {
    let endpoint = endpoint_with(gateway_setup(), fixed_prices("0.001"));
    let fake = FakeGateway::new(
        200,
        headers(&[("content-type", "text/plain")]),
        vec![Ok(Bytes::from_static(b"not json"))],
    );
    let reply = forward(
        Arc::clone(&endpoint),
        &fake,
        Route::Chat,
        &HeaderMap::new(),
        object("{}"),
    )
    .await;
    let (_, _headers, stream) = stream_parts(reply);
    drain(stream).await;
    let usage = endpoint.usage();
    assert_eq!(usage.input_tokens, 0);
    assert_eq!(usage.output_tokens, 0);
    assert_eq!(usage.calls, 1);
    assert_eq!(endpoint.cost(), dec("0"));
}

#[rstest]
#[case::success(200_u16, 1_u64)]
#[case::redirect(399_u16, 1_u64)]
#[case::client_error(400_u16, 0_u64)]
#[case::server_error(500_u16, 0_u64)]
#[tokio::test]
async fn status_400_and_above_records_nothing(#[case] status: u16, #[case] expected: u64) {
    let endpoint = endpoint_with(gateway_setup(), fixed_prices("0.001"));
    let fake = FakeGateway::new(
        status,
        headers(&[("content-type", "text/event-stream")]),
        vec![Ok(data_event(USAGE_EVENT))],
    );
    let reply = forward(
        Arc::clone(&endpoint),
        &fake,
        Route::Messages,
        &HeaderMap::new(),
        object("{}"),
    )
    .await;
    let (_, _headers, body) = stream_parts(reply);
    drain(body).await;
    assert_eq!(endpoint.usage().calls, expected);
}

#[tokio::test]
async fn a_body_dropped_before_its_end_still_records_what_it_saw() {
    let endpoint = endpoint_with(gateway_setup(), fixed_prices("0.001"));
    let fake = FakeGateway::new(
        200,
        headers(&[("content-type", "text/event-stream")]),
        vec![Ok(data_event(USAGE_EVENT)), Ok(data_event(DELTA_EVENT))],
    );
    let reply = forward(
        Arc::clone(&endpoint),
        &fake,
        Route::Messages,
        &HeaderMap::new(),
        object("{}"),
    )
    .await;
    let (_, _headers, mut body) = stream_parts(reply);
    let first = body.next().await.unwrap().unwrap();
    assert!(!first.is_empty());
    drop(body);
    let usage = endpoint.usage();
    assert_eq!(usage.input_tokens, 11);
    assert_eq!(usage.output_tokens, 1);
    assert_eq!(usage.calls, 1);
}

#[tokio::test]
async fn the_cost_header_becomes_the_recorded_cost() {
    let endpoint = endpoint_with(gateway_setup(), fixed_prices("0.001"));
    let fake = FakeGateway::new(
        200,
        headers(&[
            ("content-type", "application/json"),
            ("x-litellm-response-cost", "0.25"),
        ]),
        vec![Ok(Bytes::from_static(
            br#"{"usage":{"prompt_tokens":3,"completion_tokens":4}}"#,
        ))],
    );
    let reply = forward(
        Arc::clone(&endpoint),
        &fake,
        Route::Chat,
        &HeaderMap::new(),
        object("{}"),
    )
    .await;
    let (_, _headers, stream) = stream_parts(reply);
    drain(stream).await;
    assert_eq!(endpoint.cost(), dec("0.25"));
}

#[tokio::test]
async fn a_missing_cost_header_falls_back_to_compute_cost_with_the_body_model() {
    let mut setup = gateway_setup();
    setup.model = None;
    let recorder = Arc::new(TokenPrices::new(dec("0.001")));
    let endpoint = endpoint_with(setup, Arc::clone(&recorder));
    let fake = FakeGateway::new(
        200,
        headers(&[("content-type", "application/json")]),
        vec![Ok(Bytes::from_static(
            br#"{"usage":{"prompt_tokens":3,"completion_tokens":4}}"#,
        ))],
    );
    let body = object(r#"{"model":"claude-body"}"#);
    let reply = forward(
        Arc::clone(&endpoint),
        &fake,
        Route::Chat,
        &HeaderMap::new(),
        body,
    )
    .await;
    let (_, _headers, stream) = stream_parts(reply);
    drain(stream).await;
    assert_eq!(endpoint.cost(), dec("0.007"));
    assert_eq!(recorder.models(), vec![String::from("claude-body")]);
}

#[test]
fn cost_model_prefers_the_endpoint_model() {
    let body = object(r#"{"model":"claude-body"}"#);
    assert_eq!(
        cost_model(Some(ENDPOINT_MODEL), &body),
        Some(String::from(ENDPOINT_MODEL))
    );
}

#[test]
fn cost_model_falls_back_to_a_string_body_model() {
    let body = object(r#"{"model":"claude-body"}"#);
    assert_eq!(cost_model(None, &body), Some(String::from("claude-body")));
}

#[test]
fn cost_model_ignores_a_body_model_that_is_not_a_string() {
    assert_eq!(cost_model(None, &object(r#"{"model":7}"#)), None);
    assert_eq!(cost_model(None, &object("{}")), None);
}

#[tokio::test]
async fn an_endpoint_without_a_gateway_returns_a_500_harness_error() {
    let endpoint = endpoint_with(sdk_setup(), fixed_prices("0.001"));
    let fake = FakeGateway::new(200, HeaderMap::new(), Vec::new());
    let reply = forward(
        endpoint,
        &fake,
        Route::Messages,
        &HeaderMap::new(),
        object("{}"),
    )
    .await;
    let (status, body) = error_parts(reply);
    assert_eq!(status, 500);
    assert_eq!(body.error.error_type, "HarnessError");
    assert_eq!(body.error.message, "gateway client is not started");
}

#[tokio::test]
async fn an_invalid_gateway_base_url_returns_an_invalid_url_error() {
    let mut setup = gateway_setup();
    let mut target = gateway();
    target.api_base = String::from("not a url");
    setup.gateway = Some(target);
    let endpoint = endpoint_with(setup, fixed_prices("0.001"));
    let fake = FakeGateway::new(200, HeaderMap::new(), Vec::new());
    let reply = forward(
        endpoint,
        &fake,
        Route::Messages,
        &HeaderMap::new(),
        object("{}"),
    )
    .await;
    let (status, body) = error_parts(reply);
    assert_eq!(status, 500);
    assert_eq!(body.error.error_type, "InvalidURL");
}

#[tokio::test]
async fn invalid_gateway_credentials_return_a_500_invalid_header_error() {
    let mut setup = gateway_setup();
    let mut target = gateway();
    target.api_key = SecretString::from(String::from("sk-bad\nkey"));
    setup.gateway = Some(target);
    let endpoint = endpoint_with(setup, fixed_prices("0.001"));
    let fake = FakeGateway::new(200, HeaderMap::new(), Vec::new());
    let reply = forward(
        endpoint,
        &fake,
        Route::Messages,
        &HeaderMap::new(),
        object("{}"),
    )
    .await;
    let (status, body) = error_parts(reply);
    assert_eq!(status, 500);
    assert_eq!(body.error.error_type, "InvalidHeader");
    assert!(body.error.message.contains("authorization"));
    assert!(fake.into_requests().is_empty());
}

#[test]
fn transport_errors_keep_the_httpx_class_name() {
    assert_eq!(
        transport_error_type(&TransportError::Closed),
        "HarnessError"
    );
    assert_eq!(
        transport_error_type(&TransportError::MultipartBoundary {
            boundary: String::new(),
        }),
        "LocalProtocolError"
    );
    assert_eq!(
        transport_error_type(&TransportError::TooManyRedirects { limit: 3 }),
        "TooManyRedirects"
    );
    assert_eq!(
        transport_error_type(&TransportError::RedirectUserinfo),
        "InvalidURL"
    );
}

#[test]
fn redirect_and_limit_transport_errors_keep_their_class_name() {
    assert_eq!(
        transport_error_type(&TransportError::DrainTimeout { remaining: 2 }),
        "TimeoutException"
    );
    assert_eq!(
        transport_error_type(&TransportError::RedirectBody),
        "LocalProtocolError"
    );
    assert_eq!(
        transport_error_type(&TransportError::Rejected(HttpError::Timeout)),
        "ProxyError"
    );
    assert_eq!(
        transport_error_type(&TransportError::HeadersTooLarge { limit: 9 }),
        "HTTPError"
    );
}

#[test]
fn header_and_redirect_transport_errors_keep_their_class_name() {
    assert_eq!(
        transport_error_type(&TransportError::InvalidHeader {
            name: String::from("authorization"),
            source: HeaderValue::from_str("a\nb").unwrap_err(),
        }),
        "InvalidHeader"
    );
    assert_eq!(
        transport_error_type(&TransportError::MultipartBoundaryHeader {
            boundary: String::from("part"),
            source: HeaderValue::from_str("a\nb").unwrap_err(),
        }),
        "LocalProtocolError"
    );
    assert_eq!(
        transport_error_type(&TransportError::RedirectScheme {
            scheme: Box::<str>::from("ftp"),
        }),
        "InvalidURL"
    );
    assert_eq!(
        transport_error_type(&TransportError::RedirectUrl {
            source: Url::parse("::").unwrap_err(),
        }),
        "InvalidURL"
    );
}

const MOVED: &[u8] =
    b"HTTP/1.1 302 Found\r\nlocation: /v1/moved\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
const FOUND: &[u8] =
    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\nconnection: close\r\n\r\n{\"ok\":true}";

async fn serve_redirect(listener: TcpListener) -> usize {
    let mut served = 0_usize;
    for response in [MOVED, FOUND] {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let mut request = [0_u8; 4096];
        let read = stream.read(&mut request).await.unwrap_or_default();
        assert!(read > 0, "the client sent no request");
        let _written = stream.write_all(response).await;
        served = served.saturating_add(1);
    }
    served
}

#[tokio::test]
async fn a_redirecting_gateway_is_followed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut setup = gateway_setup();
    let mut target = gateway();
    target.api_base = format!("http://{address}");
    setup.gateway = Some(target);
    let endpoint = endpoint_with(setup, fixed_prices("0.001"));
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let sender = ProxiedGateway {
        client: ProxiedClient::build(base_builder(), &policy, TransportLimits::DEFAULT).unwrap(),
    };
    let incoming = HeaderMap::new();
    let (reply, served) = timeout(Duration::from_secs(10), async {
        tokio::join!(
            forward(
                Arc::clone(&endpoint),
                &sender,
                Route::Messages,
                &incoming,
                object("{}"),
            ),
            serve_redirect(listener),
        )
    })
    .await
    .unwrap();
    let (status, _headers, body) = stream_parts(reply);
    assert_eq!(status, 200);
    assert_eq!(drain(body).await, b"{\"ok\":true}".to_vec());
    assert_eq!(served, 2);
    assert_eq!(endpoint.usage().calls, 1);
}
