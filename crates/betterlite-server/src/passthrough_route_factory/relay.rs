use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_form::values::FormParts;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::error::HttpError;
use betterlite_http::passthrough::construct_url_with_subpath;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;

use self::parse::{ParsedEnvelope, content_type_of, merged_query, parsed_envelope, request_query};
use super::ports::{PassThroughRelay, SseOpener};
use super::state::take_passthrough_state;
use super::{EndpointCall, PassThroughRouteParams, read_request_body};
use crate::api::request_form::decode_request_form;
use crate::first_byte_sse::{ProducedResponse, StreamedResponse};
use crate::pass_through_lifecycle::handler::{PassThroughReply, ReplyBody};
use crate::pass_through_lifecycle::request_prep::types::{
    IncomingBody, IncomingRequest, PassThroughArgs,
};
use crate::pass_through_logging::byte_relay::RelayError;

mod parse;

// the URL branch's endpoint function: parse the request, relay it, wrap the relay in the SSE opener
pub struct UrlBranch {
    pub(super) params: PassThroughRouteParams,
    pub(super) relay: Arc<dyn PassThroughRelay>,
    pub(super) sse: Arc<dyn SseOpener>,
    pub(super) ping_interval_seconds: Option<PingSetting>,
}

struct RelayInput {
    args: PassThroughArgs,
    incoming: IncomingRequest,
    key: UserAPIKeyAuth,
    stream: bool,
}

pub(super) async fn call_url(
    branch: &UrlBranch,
    call: EndpointCall<'_>,
) -> Result<Response, Box<ProxyException>> {
    let RelayInput {
        args,
        incoming,
        key,
        stream,
    } = prepare(branch, call).await?;
    let ping = if stream {
        branch.ping_interval_seconds.clone()
    } else {
        None
    };
    let relay = Arc::clone(&branch.relay);
    let produced: BoxFuture<'static, Result<ProducedResponse, Box<ProxyException>>> =
        Box::pin(async move {
            relay
                .relay(&args, &incoming, &key)
                .await
                .map(reply_response)
        });
    branch.sse.open(produced, ping).await
}

async fn prepare(
    branch: &UrlBranch,
    call: EndpointCall<'_>,
) -> Result<RelayInput, Box<ProxyException>> {
    let request = call.request;
    let key = call.auth;
    let subpath = call.subpath.unwrap_or_default();
    let content_type = content_type_of(request.headers());
    let query = request_query(request.uri());
    let bytes = read_request_body(request).await?;
    let ParsedEnvelope {
        query_params,
        custom_body,
        stream,
    } = parsed_envelope(&content_type, &bytes, &query)?;
    let state = take_passthrough_state(request.extensions_mut());
    let body_from_state = state.as_ref().and_then(|held| held.custom_body.clone());
    let raw_body = state.and_then(|held| held.raw_body);
    let launched = branch.params.is_streaming_request.unwrap_or(false) || stream.unwrap_or(false);
    let final_query = merged_query(query_params, branch.params.query_params.as_ref());
    let args = relay_args(
        branch,
        subpath,
        final_query,
        body_from_state.or(custom_body),
        launched,
    );
    let incoming = incoming_request(request, bytes, &content_type, &query, raw_body);
    Ok(RelayInput {
        args,
        incoming,
        key: key.clone(),
        stream: launched,
    })
}

fn relay_args(
    branch: &UrlBranch,
    subpath: &str,
    query_params: IndexMap<String, String>,
    custom_body: Option<JsonMap>,
    stream: bool,
) -> PassThroughArgs {
    let params = &branch.params;
    PassThroughArgs {
        target: construct_url_with_subpath(
            &params.target,
            subpath,
            params.include_subpath.unwrap_or(false),
        ),
        custom_headers: params.custom_headers.clone(),
        custom_body,
        forward_headers: params.forward_headers,
        merge_query_params: params.merge_query_params,
        query_params: Some(query_params),
        default_query_params: params.default_query_params.clone(),
        stream: Some(stream),
        cost_per_request: params.cost_per_request,
        custom_llm_provider: params.custom_llm_provider.clone(),
        guardrails_config: params.guardrails.clone(),
        timeout: params.timeout,
    }
}

fn incoming_request(
    request: &Request,
    bytes: Bytes,
    content_type: &str,
    query: &IndexMap<String, String>,
    raw_body: Option<Bytes>,
) -> IncomingRequest {
    let form = multipart_form(content_type, &bytes);
    IncomingRequest {
        method: request.method().clone(),
        headers: request.headers().clone(),
        query_params: query.clone(),
        body: IncomingBody { bytes, form },
        signed_raw_body: raw_body,
    }
}

// pass_through_request decodes the multipart parts itself, so the factory hands it the same parts
fn multipart_form(content_type: &str, bytes: &[u8]) -> Option<FormParts> {
    if !content_type.contains("multipart/form-data") {
        return None;
    }
    decode_request_form(bytes, content_type.as_bytes(), &ApiLimits::default()).ok()
}

fn reply_response(reply: PassThroughReply) -> ProducedResponse {
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let headers = header_map(&reply.headers);
    match reply.body {
        ReplyBody::Bytes(bytes) => {
            let mut response = Response::new(Body::from(bytes));
            *response.status_mut() = status;
            *response.headers_mut() = headers;
            ProducedResponse::Plain(response)
        }
        ReplyBody::Stream(stream) => ProducedResponse::Streaming(StreamedResponse {
            status,
            headers,
            body: stream.map(upstream_error).boxed(),
        }),
    }
}

fn upstream_error(result: Result<Bytes, RelayError>) -> Result<Bytes, HttpError> {
    result.map_err(|error| match error {
        RelayError::Upstream(source) => source,
    })
}

fn header_map(headers: &IndexMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(header_value) = HeaderValue::from_str(value) else {
            continue;
        };
        map.insert(header_name, header_value);
    }
    map
}
