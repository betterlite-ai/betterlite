use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_http::passthrough::{error_body::ChunkStream, get_response_headers};
use betterlite_http::proxy::StreamResponse;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::usage::UpstreamReportedUsage;
use bytes::Bytes;
use futures_util::StreamExt as _;
use http::header::HeaderMap;

use super::super::request_prep::types::{IncomingRequest, PreparedRequest, ResponseView};
use super::errors::HandlerFailure;
use super::logging::call_log_snapshot;
use super::reply::{apply_header_map, index_map_of};
use super::sse::SseRelay;
use super::{HandlerDeps, PassThroughHandler, PassThroughReply, ReplyBody};
use betterlite_server_passthrough::pass_through_logging::byte_relay::{
    RelayError, RelayInput, relay_response_bytes,
};
use betterlite_server_passthrough::pass_through_logging::success_completion::exchange::{
    ExchangeBody, UpstreamExchange,
};
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PassThroughRequestState;

// what the after-send half of pass_through_request has built by the time it picks a response shape
pub(super) struct ReplyCall<'call> {
    pub(super) handler: &'call PassThroughHandler,
    pub(super) prepared: PreparedRequest,
    pub(super) response: StreamResponse,
    pub(super) req: &'call IncomingRequest,
    pub(super) auth: &'call UserAPIKeyAuth,
    pub(super) usage: Option<UpstreamReportedUsage>,
}

// the shape the after-send half answers with: the SSE stream or the untouched relay
pub(super) enum ReplyShape {
    Streamed,
    Relayed,
}

impl ReplyCall<'_> {
    // an explicit stream or a detected SSE Content-Type relays with keepalive pings, anything else streams as it lands
    pub(super) async fn reply(self, shape: ReplyShape) -> Result<PassThroughReply, HandlerFailure> {
        match shape {
            ReplyShape::Streamed => {
                let call = SseRelay {
                    handler: self.handler,
                    prepared: &self.prepared,
                    req: self.req,
                    auth: self.auth,
                    usage: self.usage,
                };
                call.reply(self.response).await
            }
            ReplyShape::Relayed => {
                let status = self.response.response.status().as_u16();
                let view = ResponseView {
                    status,
                    headers: self.response.response.headers().clone(),
                };
                let headers = relayed_headers(
                    &self.handler.deps,
                    &self.prepared,
                    self.auth,
                    &view,
                    &self.req.headers,
                )?;
                Ok(PassThroughReply {
                    status,
                    headers: index_map_of(&headers),
                    body: self.relay_body(),
                })
            }
        }
    }

    // the relay does its own success logging once the client has read the body to the end
    fn relay_body(self) -> ReplyBody {
        let status = self.response.response.status().as_u16();
        let upstream_headers = self.response.response.headers().clone();
        let body_stream = self.response.body_stream();
        let Some(call_log) = call_log_snapshot(&self.prepared.logging_obj.object) else {
            return Self::unlogged_body(body_stream);
        };
        let url_route = self.prepared.url.to_string();
        let input = RelayInput {
            stream: body_stream.map(|item| item.map(Bytes::from)).boxed(),
            exchange: UpstreamExchange {
                status_code: status,
                response_headers: upstream_headers,
                request_method: self.req.method.clone(),
                request_url: self.prepared.url,
                request_headers: self.prepared.upstream_headers,
                body: ExchangeBody::NotRead,
            },
            request_body: self.prepared.body,
            url_route,
            start_time: self.prepared.start_time,
            logging_obj: Arc::clone(&self.prepared.logging_obj.object),
            call_log,
            custom_llm_provider: self.prepared.custom_llm_provider,
            state: PassThroughRequestState {
                call: self.prepared.state.call,
                payload: self.prepared.state.payload,
            },
            kwargs: PassThroughLoggingKwargs {
                entries: self.prepared.kwargs.to_data(),
            },
            completion: Arc::clone(&self.handler.deps.completion),
            queue: Arc::clone(&self.handler.deps.worker),
            binder: Arc::clone(&self.handler.deps.binder),
        };
        ReplyBody::Stream(relay_response_bytes(input).boxed())
    }

    // a relay whose logging object lost its state still streams, it only skips the logging
    fn unlogged_body(body_stream: ChunkStream) -> ReplyBody {
        tracing::error!("The pass-through logging object had no state for the relayed response");
        ReplyBody::Stream(
            body_stream
                .map(|item| item.map(Bytes::from).map_err(RelayError::Upstream))
                .boxed(),
        )
    }
}

// get_custom_headers with the target url as the api base, then the response headers hook on top
pub(super) fn relayed_headers(
    deps: &HandlerDeps,
    prepared: &PreparedRequest,
    auth: &UserAPIKeyAuth,
    view: &ResponseView,
    request_headers: &HeaderMap,
) -> Result<HeaderMap, HandlerFailure> {
    let api_base = prepared.url.as_str().to_owned();
    let custom = deps
        .headers
        .custom_headers(auth, &prepared.call_id, Some(&api_base));
    let callback = deps
        .hooks
        .post_call_headers_hook(&prepared.body, auth, view, request_headers)
        .map_err(|error| HandlerFailure::from_error(prepared, &error))?;
    // the hook's headers update over the custom ones, so the hook wins a repeated name
    let mut merged = custom;
    merged.extend(callback.unwrap_or_default());
    Ok(get_response_headers(
        &view.headers,
        None,
        Some(&apply_header_map(HeaderMap::new(), Some(merged))),
    ))
}
