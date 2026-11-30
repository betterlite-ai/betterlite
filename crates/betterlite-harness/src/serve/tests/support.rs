use std::future::pending;
use std::mem::take;
use std::str::from_utf8;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_sdk::call_setup::RequestMap;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};
use http::header::AUTHORIZATION;
use http::{HeaderMap, HeaderValue, Method};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::Notify;

use crate::context::GatewayTarget;
use crate::endpoint::cost::{CostError, CostPerToken};
use crate::endpoint::random::RandomBytes;
use crate::endpoint::route::Route;
use crate::endpoint::{EndpointSetup, ModelEndpoint};
use crate::relay::gateway::{GatewayRequest, GatewayResponse, GatewaySend};
use crate::relay::sdk::{SdkCallError, SdkCalls, SdkChunk, SdkReply};
use crate::serve::{EndpointServer, HARNESS_ENDPOINT_HOST};
use crate::types::{Harness, JsonObject};

pub(crate) const ENDPOINT_MODEL: &str = "gpt-4o";
pub(crate) const SESSION_KEY: &str = "sk-session-key";
pub(crate) const GATEWAY_KEY: &str = "sk-gateway-key";
pub(crate) const GATEWAY_BASE: &str = "http://127.0.0.1:4000";
pub(crate) const API_BASE: &str = "http://api.example.test";

pub(crate) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn token(endpoint: &ModelEndpoint) -> String {
    endpoint.token.expose_secret().to_owned()
}

pub(crate) fn bearer(session: &str) -> String {
    format!("Bearer {session}")
}

pub(crate) fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(*name, HeaderValue::from_str(value).unwrap());
    }
    map
}

pub(crate) fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

pub(crate) fn endpoint(model: Option<&str>, gateway: bool) -> Arc<ModelEndpoint> {
    let setup = EndpointSetup {
        harness: Harness::ClaudeCode,
        model: model.map(str::to_owned),
        gateway: gateway.then_some(GatewayTarget {
            api_base: String::from(GATEWAY_BASE),
            api_key: SecretString::from(GATEWAY_KEY.to_owned()),
        }),
        api_key: Some(SecretString::from(SESSION_KEY.to_owned())),
        api_base: Some(String::from(API_BASE)),
        metadata: JsonObject::new(),
    };
    Arc::new(ModelEndpoint::new(setup, Arc::new(ZeroPrices), &FixedRandom).unwrap())
}

pub(crate) async fn sdk_server(endpoint: Arc<ModelEndpoint>, sdk: Arc<FakeSdk>) -> EndpointServer {
    EndpointServer::start(endpoint, None, sdk).await.unwrap()
}

pub(crate) async fn gateway_server(
    endpoint: Arc<ModelEndpoint>,
    gateway: Arc<FakeGateway>,
) -> EndpointServer {
    let unexpected = FakeSdk::failing(
        "HarnessError",
        "the gateway endpoint called the sdk",
        Some(500),
    );
    EndpointServer::start(endpoint, Some(gateway), unexpected)
        .await
        .unwrap()
}

pub(crate) struct ZeroPrices;

impl CostPerToken for ZeroPrices {
    fn cost_per_token(
        &self,
        _model: &str,
        _input: u64,
        _output: u64,
    ) -> Result<Decimal, CostError> {
        Ok(Decimal::ZERO)
    }
}

pub(crate) struct FixedRandom;

impl RandomBytes for FixedRandom {
    fn fill(&self, buffer: &mut [u8]) -> Result<(), getrandom::Error> {
        buffer.fill(0x2a);
        Ok(())
    }
}

pub(crate) enum Script {
    Complete(JsonObject),
    Chunks(Vec<Bytes>),
    ChunksThenPending(Vec<Bytes>),
    Pending,
    Fail(&'static str, &'static str, Option<u16>),
}

pub(crate) struct FakeSdk {
    script: Script,
    calls: Mutex<Vec<(Route, RequestMap)>>,
    entered: Notify,
}

impl FakeSdk {
    pub(crate) fn complete(body: JsonObject) -> Arc<Self> {
        Arc::new(Self::with(Script::Complete(body)))
    }

    pub(crate) fn chunks(chunks: Vec<Bytes>) -> Arc<Self> {
        Arc::new(Self::with(Script::Chunks(chunks)))
    }

    pub(crate) fn chunks_then_pending(chunks: Vec<Bytes>) -> Arc<Self> {
        Arc::new(Self::with(Script::ChunksThenPending(chunks)))
    }

    pub(crate) fn pending() -> Arc<Self> {
        Arc::new(Self::with(Script::Pending))
    }

    pub(crate) fn failing(
        error_type: &'static str,
        message: &'static str,
        status: Option<u16>,
    ) -> Arc<Self> {
        Arc::new(Self::with(Script::Fail(error_type, message, status)))
    }

    fn with(script: Script) -> Self {
        Self {
            script,
            calls: Mutex::new(Vec::new()),
            entered: Notify::new(),
        }
    }

    pub(crate) fn calls(&self) -> Vec<(Route, RequestMap)> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) async fn wait_until_called(&self) {
        self.entered.notified().await;
    }

    async fn answer(&self, route: Route, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.calls.lock().unwrap().push((route, args.clone()));
        self.entered.notify_one();
        match &self.script {
            Script::Complete(body) => Ok(SdkReply::Complete {
                body: body.clone(),
                hidden_cost: None,
            }),
            Script::Chunks(chunks) => Ok(SdkReply::Stream(chunk_stream(chunks))),
            Script::ChunksThenPending(chunks) => Ok(SdkReply::Stream(chunks_then_pending(chunks))),
            Script::Pending => pending::<Result<SdkReply, SdkCallError>>().await,
            Script::Fail(error_type, message, status) => Err(SdkCallError {
                error_type: String::from(*error_type),
                message: String::from(*message),
                status: *status,
            }),
        }
    }
}

#[async_trait]
impl SdkCalls for FakeSdk {
    async fn messages(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.answer(Route::Messages, args).await
    }

    async fn chat(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.answer(Route::Chat, args).await
    }

    async fn responses(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.answer(Route::Responses, args).await
    }
}

fn chunk_stream(chunks: &[Bytes]) -> BoxStream<'static, Result<SdkChunk, SdkCallError>> {
    let owned = chunks.to_vec();
    stream::iter(
        owned
            .into_iter()
            .map(|chunk| Ok::<SdkChunk, SdkCallError>(SdkChunk::Bytes(chunk))),
    )
    .boxed()
}

fn chunks_then_pending(chunks: &[Bytes]) -> BoxStream<'static, Result<SdkChunk, SdkCallError>> {
    chunk_stream(chunks)
        .chain(stream::pending::<Result<SdkChunk, SdkCallError>>())
        .boxed()
}

#[derive(Clone)]
pub(crate) struct SentRequest {
    pub(crate) method: Method,
    pub(crate) url: String,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct FakeGateway {
    status: u16,
    headers: HeaderMap,
    chunks: Vec<Bytes>,
    requests: Mutex<Vec<SentRequest>>,
}

impl FakeGateway {
    pub(crate) fn new(status: u16, headers: HeaderMap, chunks: Vec<Bytes>) -> Arc<Self> {
        Arc::new(Self {
            status,
            headers,
            chunks,
            requests: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn requests(&self) -> Vec<SentRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl GatewaySend for FakeGateway {
    async fn send(&self, request: GatewayRequest) -> Result<GatewayResponse, TransportError> {
        self.requests.lock().unwrap().push(SentRequest {
            method: request.method,
            url: request.url.to_string(),
            headers: request.headers,
            body: request.body,
        });
        let body =
            stream::iter(self.chunks.clone().into_iter().map(Ok::<Bytes, HttpError>)).boxed();
        Ok(GatewayResponse {
            status: self.status,
            headers: self.headers.clone(),
            body,
        })
    }
}

pub(crate) fn assert_gateway_forward(gateway: &FakeGateway, session_token: &str) {
    let sent = gateway.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::POST);
    assert_eq!(sent[0].url, format!("{GATEWAY_BASE}/v1/messages"));
    let forwarded: JsonObject = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(
        forwarded.get("model").and_then(|value| value.as_str()),
        Some(ENDPOINT_MODEL)
    );
    assert_eq!(
        forwarded.get("input").and_then(|value| value.as_str()),
        Some("hi")
    );
    let authorization = sent[0]
        .headers
        .get(AUTHORIZATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(authorization, format!("Bearer {GATEWAY_KEY}"));
    assert_ne!(authorization, format!("Bearer {session_token}"));
}

pub(crate) fn request_bytes(
    method: &str,
    path: &str,
    extra: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    let mut text = format!(
        "{method} {path} HTTP/1.1\r\nHost: {HARNESS_ENDPOINT_HOST}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in extra {
        text.push_str(name);
        text.push_str(": ");
        text.push_str(value);
        text.push_str("\r\n");
    }
    text.push_str("\r\n");
    let mut bytes = text.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

pub(crate) async fn connects(port: u16) -> bool {
    TcpStream::connect((HARNESS_ENDPOINT_HOST, port))
        .await
        .is_ok()
}

pub(crate) struct TestClient {
    stream: TcpStream,
    buffered: Vec<u8>,
}

impl TestClient {
    pub(crate) async fn connect(port: u16) -> Self {
        let stream = TcpStream::connect((HARNESS_ENDPOINT_HOST, port))
            .await
            .unwrap();
        Self {
            stream,
            buffered: Vec::new(),
        }
    }

    pub(crate) async fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
    }

    pub(crate) async fn call(
        &mut self,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: &[u8],
    ) -> Reply {
        self.send_raw(&request_bytes(method, path, extra, body))
            .await;
        self.read_reply().await
    }

    pub(crate) async fn read_head(&mut self) -> ReplyHead {
        while find(&self.buffered, b"\r\n\r\n").is_none() {
            assert!(
                self.fill().await,
                "the connection closed before a response head arrived"
            );
        }
        let end = find(&self.buffered, b"\r\n\r\n").unwrap();
        let raw: Vec<u8> = self.buffered.drain(..end.saturating_add(4)).collect();
        parse_head(&raw)
    }

    pub(crate) async fn read_reply(&mut self) -> Reply {
        let head = self.read_head().await;
        let body = match head.mode {
            BodyMode::Length(length) => self.take_bytes(length).await,
            BodyMode::Chunked => self.read_chunked().await,
            BodyMode::Close => self.read_rest().await,
        };
        Reply {
            status: head.status,
            headers: head.headers,
            body,
        }
    }

    pub(crate) async fn read_rest(&mut self) -> Vec<u8> {
        while self.fill().await {}
        take(&mut self.buffered)
    }

    async fn fill(&mut self) -> bool {
        let mut chunk = [0_u8; 4096];
        match self.stream.read(&mut chunk).await {
            Ok(0) | Err(_) => false,
            Ok(read) => {
                self.buffered.extend_from_slice(&chunk[..read]);
                true
            }
        }
    }

    async fn take_bytes(&mut self, length: usize) -> Vec<u8> {
        while self.buffered.len() < length {
            assert!(
                self.fill().await,
                "the connection closed before the body arrived"
            );
        }
        self.buffered.drain(..length).collect()
    }

    pub(crate) async fn read_chunk(&mut self) -> Vec<u8> {
        let line = self.read_line().await;
        let size = usize::from_str_radix(line.trim(), 16).unwrap();
        let chunk = self.take_bytes(size).await;
        let _ending = self.take_bytes(2).await;
        chunk
    }

    async fn read_chunked(&mut self) -> Vec<u8> {
        let mut body = Vec::new();
        loop {
            let chunk = self.read_chunk().await;
            if chunk.is_empty() {
                return body;
            }
            body.extend_from_slice(&chunk);
        }
    }

    async fn read_line(&mut self) -> String {
        loop {
            if let Some(position) = find(&self.buffered, b"\r\n") {
                let line: Vec<u8> = self.buffered.drain(..position.saturating_add(2)).collect();
                return String::from_utf8(line).unwrap();
            }
            assert!(
                self.fill().await,
                "the connection closed inside a chunked body"
            );
        }
    }
}

pub(crate) async fn call_with_token(
    client: &mut TestClient,
    session: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> Reply {
    let authorization = bearer(session);
    client
        .call(
            method,
            path,
            &[("Authorization", authorization.as_str())],
            body,
        )
        .await
}

pub(crate) struct Reply {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Reply {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        header_value(&self.headers, name)
    }

    pub(crate) fn json(&self) -> JsonObject {
        serde_json::from_slice(&self.body).unwrap()
    }
}

pub(crate) struct ReplyHead {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) mode: BodyMode,
}

#[derive(Clone, Copy)]
pub(crate) enum BodyMode {
    Length(usize),
    Chunked,
    Close,
}

fn parse_head(raw: &[u8]) -> ReplyHead {
    let text = from_utf8(raw).unwrap();
    let mut lines = text.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.to_owned(), value.trim_start().to_owned()));
        }
    }
    let mode = body_mode(&headers);
    ReplyHead {
        status,
        headers,
        mode,
    }
}

fn body_mode(headers: &[(String, String)]) -> BodyMode {
    let chunked =
        header_value(headers, "transfer-encoding").is_some_and(|value| value.contains("chunked"));
    if chunked {
        return BodyMode::Chunked;
    }
    header_value(headers, "content-length")
        .and_then(|value| value.parse().ok())
        .map_or(BodyMode::Close, BodyMode::Length)
}

fn header_value<'headers>(
    headers: &'headers [(String, String)],
    name: &str,
) -> Option<&'headers str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
