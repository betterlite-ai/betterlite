use async_trait::async_trait;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject;
use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_http::passthrough::get_response_headers;
use indexmap::IndexMap;

use super::metadata::router_request_metadata;
use super::relay::{UpstreamResponse, header_map, relay_upstream_bytes, relay_upstream_response};
use super::request_facts::request_headers;
use super::streaming::{content_type, is_json_content_type};
use crate::keepalive_interval::coerce_keepalive_interval;
use crate::mcp::oauth_routes::wire::query_parameters;
use crate::pass_through_lifecycle::handler::ports::{SseByteStream, SseKeepalive};
use crate::saml_entrypoints::error::internal_error;

// the call allm_passthrough_route receives; content, data, files, params, headers and cookies are the None it always passes
pub struct RouterPassthroughCall {
    pub model: String,
    pub method: String,
    pub endpoint: String,
    pub request_query_params: IndexMap<String, String>,
    pub request_headers: IndexMap<String, String>,
    pub json: Option<JsonValue>,
    pub stream: bool,
    pub litellm_metadata: Metadata,
}

// the three result shapes _relay_router_model relays
pub enum RouterPassthroughReply {
    Buffered(UpstreamResponse),
    ByteStream(SseByteStream),
    StatusStream {
        status: u16,
        headers: Vec<(String, String)>,
        stream: SseByteStream,
    },
}

pub enum RouterPassthroughError {
    UpstreamStatus(UpstreamResponse),
    Other(String),
}

// Router.allm_passthrough_route, reduced to the router-model passthrough call
#[async_trait]
pub trait RouterPassthrough: Send + Sync {
    async fn passthrough_route(
        &self,
        call: RouterPassthroughCall,
    ) -> Result<RouterPassthroughReply, RouterPassthroughError>;
}

pub struct RouterRelayDeps<'deps> {
    pub router: &'deps dyn RouterPassthrough,
    pub keepalive: &'deps dyn SseKeepalive,
    pub settings: &'deps assistant_keepalive::Settings,
}

pub struct RouterRelayCall<'call> {
    pub model: &'call str,
    pub endpoint: &'call str,
    // owned: a shared reference to the request is not Send, and the router call is its last reader
    pub request: Request,
    pub body: &'call JsonObject,
    pub streaming: bool,
    pub auth: &'call UserAPIKeyAuth,
}

impl RouterRelayCall<'_> {
    // the allm_passthrough_route arguments, with json only when the request content type is JSON
    fn into_passthrough_call(self, metadata: Metadata) -> RouterPassthroughCall {
        let request_content_type = content_type(&self.request);
        RouterPassthroughCall {
            model: self.model.to_owned(),
            method: self.request.method().as_str().to_owned(),
            endpoint: self.endpoint.to_owned(),
            request_query_params: query_parameters(self.request.uri().query()),
            request_headers: request_headers(self.request.headers()),
            json: is_json_content_type(&request_content_type)
                .then_some(JsonValue::Object(self.body.clone().into_iter().collect())),
            stream: self.streaming,
            litellm_metadata: metadata,
        }
    }
}

// _relay_router_model: one router passthrough call, relayed in the shape the stream flag asks for
pub async fn relay_router_model(deps: &RouterRelayDeps<'_>, call: RouterRelayCall<'_>) -> Response {
    let metadata = match router_request_metadata(call.auth) {
        Ok(metadata) => metadata,
        Err(error) => {
            tracing::error!(%error, "the router passthrough metadata could not be built");
            return internal_error();
        }
    };
    let streaming = call.streaming;
    let passthrough = call.into_passthrough_call(metadata);
    let reply = match deps.router.passthrough_route(passthrough).await {
        Ok(reply) => reply,
        Err(RouterPassthroughError::UpstreamStatus(upstream)) => {
            return relay_upstream_response(upstream);
        }
        Err(RouterPassthroughError::Other(message)) => {
            tracing::error!(%message, "the router passthrough call failed");
            return internal_error();
        }
    };
    relayed_reply(
        reply,
        streaming,
        deps.keepalive,
        ping_seconds(deps.settings),
    )
}

fn relayed_reply(
    reply: RouterPassthroughReply,
    streaming: bool,
    keepalive: &dyn SseKeepalive,
    ping: Option<f64>,
) -> Response {
    match reply {
        RouterPassthroughReply::Buffered(upstream) if !streaming => {
            relay_upstream_response(upstream)
        }
        RouterPassthroughReply::Buffered(_upstream) => {
            tracing::error!("the router answered a streaming passthrough request with a buffer");
            internal_error()
        }
        RouterPassthroughReply::ByteStream(stream) if streaming => {
            let headers = sse_headers();
            let relayed = keepalive.wrap(relay_upstream_bytes(stream), ping, &headers);
            streaming_response(StatusCode::OK, headers, relayed)
        }
        RouterPassthroughReply::ByteStream(_stream) => {
            tracing::error!("the router answered a buffered passthrough request with a stream");
            internal_error()
        }
        RouterPassthroughReply::StatusStream {
            status,
            headers,
            stream,
        } if streaming => status_stream_response(status, &headers, stream, keepalive, ping),
        RouterPassthroughReply::StatusStream { .. } => {
            tracing::error!(
                "the router answered a buffered passthrough request with a status stream"
            );
            internal_error()
        }
    }
}

// a status stream keeps the upstream status and B3600's filtered headers, while the keepalive reads the raw ones
fn status_stream_response(
    status: u16,
    headers: &[(String, String)],
    stream: SseByteStream,
    keepalive: &dyn SseKeepalive,
    ping: Option<f64>,
) -> Response {
    let upstream_headers = header_map(headers);
    let response_headers = get_response_headers(&upstream_headers, None, None);
    let relayed = keepalive.wrap(relay_upstream_bytes(stream), ping, &upstream_headers);
    let response_status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    streaming_response(response_status, response_headers, relayed)
}

fn streaming_response(status: StatusCode, headers: HeaderMap, body: SseByteStream) -> Response {
    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

// the single sse_headers dict both the body wrapper and the bare byte-stream response read
fn sse_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers
}

fn ping_seconds(settings: &assistant_keepalive::Settings) -> Option<f64> {
    // ast-grep-ignore: no-long-names - the field keeps the name of LiteLLM's litellm_settings key, declared in betterlite-config
    let setting = settings.sse_keepalive_ping_interval_seconds.as_ref()?;
    let duration = coerce_keepalive_interval(Some(setting))?;
    Some(duration.as_secs_f64())
}
