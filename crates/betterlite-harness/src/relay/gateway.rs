mod tests;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use bytes::Bytes;
use futures_util::StreamExt as _;
use http::header::CONTENT_TYPE;
use http::{HeaderMap, Method};
use url::Url;

use crate::context::GatewayTarget;
use crate::endpoint::ModelEndpoint;
use crate::endpoint::cost::header_cost;
use crate::endpoint::errors::Failure;
use crate::endpoint::headers::{gateway_headers, response_headers};
use crate::endpoint::route::Route;
use crate::endpoint::sse::SSEUsageParser;
use crate::relay::{
    RecordGate, RelayReply, ReplyStream, SSE_MEDIA_TYPE, StreamRecorder, cost_model, error_reply,
};
use crate::types::JsonObject;

pub const HARNESS_ENDPOINT_TIMEOUT: Duration = Duration::from_secs(600);

pub struct GatewayRequest {
    pub method: Method,
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

pub struct GatewayResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: ReplyStream,
}

#[async_trait]
pub trait GatewaySend: Send + Sync {
    async fn send(&self, request: GatewayRequest) -> Result<GatewayResponse, TransportError>;
}

pub struct ProxiedGateway {
    pub client: ProxiedClient,
}

#[async_trait]
impl GatewaySend for ProxiedGateway {
    async fn send(&self, request: GatewayRequest) -> Result<GatewayResponse, TransportError> {
        let outbound = OutboundRequest {
            method: request.method,
            url: request.url,
            query: Vec::new(),
            headers: request.headers,
            body: RequestBody::Json(request.body),
            deadline: HARNESS_ENDPOINT_TIMEOUT,
        };
        // LiteLLM's shared httpx client follows redirects, so the relay does too, one re-checked hop at a time.
        let upstream = self.client.send_following(outbound).await?;
        let status = upstream.response.status().as_u16();
        let headers = upstream.response.headers().clone();
        let body = upstream
            .body_stream()
            .map(|chunk| chunk.map(Bytes::from))
            .boxed();
        Ok(GatewayResponse {
            status,
            headers,
            body,
        })
    }
}

#[must_use]
pub async fn forward(
    endpoint: Arc<ModelEndpoint>,
    sender: &dyn GatewaySend,
    route: Route,
    request_headers: &HeaderMap,
    body: JsonObject,
) -> RelayReply {
    let errors = Arc::clone(&endpoint);
    match forward_or_fail(endpoint, sender, route, request_headers, body).await {
        Ok(reply) => reply,
        Err(failure) => error_reply(&errors, &failure, None),
    }
}

async fn forward_or_fail(
    endpoint: Arc<ModelEndpoint>,
    sender: &dyn GatewaySend,
    route: Route,
    request_headers: &HeaderMap,
    body: JsonObject,
) -> Result<RelayReply, Failure> {
    let gateway = endpoint.gateway.as_ref().ok_or_else(missing_gateway)?;
    let forwarded = forwarded_body(&endpoint, body)?;
    let url = gateway_url(gateway, route)?;
    let headers = request_headers_for(request_headers, gateway, &endpoint)?;
    let encoded = body_bytes(&forwarded)?;
    let model = cost_model(endpoint.model.as_deref(), &forwarded);
    let request = GatewayRequest {
        method: Method::POST,
        url,
        headers,
        body: encoded,
    };
    let response = sender
        .send(request)
        .await
        .map_err(|error| transport_failure(&error))?;
    Ok(relay_response(endpoint, model, response))
}

fn missing_gateway() -> Failure {
    Failure {
        error_type: String::from("HarnessError"),
        message: String::from("gateway client is not started"),
        status: None,
    }
}

fn forwarded_body(endpoint: &ModelEndpoint, mut body: JsonObject) -> Result<JsonObject, Failure> {
    let Some(model) = &endpoint.model else {
        return Ok(body);
    };
    let model_value = serde_json::to_value(model).map_err(|_error| Failure {
        error_type: String::from("TypeError"),
        message: String::from("the endpoint model could not be encoded as JSON"),
        status: None,
    })?;
    body.insert(String::from("model"), model_value);
    Ok(body)
}

fn gateway_url(gateway: &GatewayTarget, route: Route) -> Result<Url, Failure> {
    let joined = format!("{}/v1/{}", gateway.api_base, route.path());
    Url::parse(&joined).map_err(|_error| Failure {
        error_type: String::from("InvalidURL"),
        message: format!("the gateway URL {joined} is not valid"),
        status: None,
    })
}

fn request_headers_for(
    incoming: &HeaderMap,
    gateway: &GatewayTarget,
    endpoint: &ModelEndpoint,
) -> Result<HeaderMap, Failure> {
    gateway_headers(incoming, gateway, endpoint.harness, &endpoint.metadata).map_err(|error| {
        Failure {
            error_type: String::from("InvalidHeader"),
            message: format!("the gateway request headers are not valid HTTP: {error}"),
            status: None,
        }
    })
}

fn body_bytes(forwarded: &JsonObject) -> Result<Vec<u8>, Failure> {
    serde_json::to_vec(forwarded).map_err(|error| Failure {
        error_type: String::from("TypeError"),
        message: format!("the request body could not be encoded as JSON: {error}"),
        status: None,
    })
}

fn transport_failure(error: &TransportError) -> Failure {
    Failure {
        error_type: transport_error_type(error).to_owned(),
        message: error.to_string(),
        status: Some(502),
    }
}

fn relay_response(
    endpoint: Arc<ModelEndpoint>,
    model: Option<String>,
    response: GatewayResponse,
) -> RelayReply {
    let status = response.status;
    let is_sse = streams_events(&response.headers);
    let headers = response_headers(&response.headers);
    let cost = header_cost(&response.headers);
    let recorder = StreamRecorder {
        endpoint,
        model,
        parser: SSEUsageParser::default(),
        collected: Vec::new(),
        is_sse,
        cost,
        gate: RecordGate::Below(status),
    };
    RelayReply::Stream {
        status,
        headers,
        media_type: None,
        body: relay_chunks(response.body, recorder),
    }
}

fn streams_events(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains(SSE_MEDIA_TYPE))
}

fn relay_chunks(mut source: ReplyStream, mut recorder: StreamRecorder) -> ReplyStream {
    async_stream::stream! {
        while let Some(chunk) = source.next().await {
            match chunk {
                Ok(bytes) => {
                    recorder.observe(&bytes);
                    yield Ok(bytes);
                }
                Err(error) => {
                    yield Err(error);
                    break;
                }
            }
        }
    }
    .boxed()
}

const fn transport_error_type(error: &TransportError) -> &'static str {
    match error {
        TransportError::Rejected(_) => "ProxyError",
        TransportError::Build(_)
        | TransportError::MultipartContentType { .. }
        | TransportError::MultipartBoundaryHeader { .. }
        | TransportError::MultipartBoundary { .. }
        | TransportError::RedirectBody => "LocalProtocolError",
        TransportError::Connect(_) => "ConnectError",
        TransportError::ConnectTimeout(_) => "ConnectTimeout",
        TransportError::Deadline(_) | TransportError::DrainTimeout { .. } => "TimeoutException",
        TransportError::Request(_)
        | TransportError::HeadersTooLarge { .. }
        | TransportError::BodyTooLarge { .. }
        | TransportError::Mock(_) => "HTTPError",
        TransportError::Body(_) => "ReadError",
        TransportError::InvalidHeader { .. } => "InvalidHeader",
        TransportError::Closed => "HarnessError",
        TransportError::TooManyRedirects { .. } => "TooManyRedirects",
        TransportError::RedirectTarget { .. }
        | TransportError::RedirectUrl { .. }
        | TransportError::RedirectUserinfo
        | TransportError::RedirectScheme { .. }
        | TransportError::InsecureRedirect => "InvalidURL",
    }
}
