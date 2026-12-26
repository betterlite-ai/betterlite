use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::{assistant_keepalive, error_body_call_id, logging_privacy};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::passthrough::{buffer_response, streaming_response};
use betterlite_logging::passthrough_logging_state::usage::apply_upstream_reported_usage;
use betterlite_logging::passthrough_stream_lifecycle::lifecycle::StreamLifecycle;
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamLoggingQueue;
use betterlite_logging::reservation_binding::ReservationBinder;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use indexmap::IndexMap;

use self::ports::{CustomHeaders, SseKeepalive};
use self::streams::{ReplyCall, ReplyShape};
use self::{buffered::buffered_reply, errors::HandlerFailure, failure::failure_reply};
use super::request_prep::prepare::RequestPrep;
use super::request_prep::send::UpstreamSender;
use super::request_prep::types::{IncomingRequest, PassThroughArgs, ProxyHooks};
use betterlite_server_passthrough::pass_through_logging::byte_relay::RelayError;
use betterlite_server_passthrough::pass_through_logging::success_completion::completion::PassThroughSuccessCompletion;

mod buffered;
pub mod errors;
mod failure;
mod jobs;
pub mod keepalive;
pub mod logging;
pub mod ports;
mod reply;
mod sse;
mod streams;
mod tests;

// the configuration sections the second half of pass_through_request reads
#[derive(Clone, Default)]
pub struct HandlerSettings {
    pub keepalive: assistant_keepalive::Settings,
    pub error_body_call_id: error_body_call_id::Settings,
    pub logging_privacy: logging_privacy::Settings,
}

pub struct HandlerDeps {
    pub prep: RequestPrep,
    pub sender: UpstreamSender,
    pub hooks: Arc<dyn ProxyHooks>,
    pub headers: Arc<dyn CustomHeaders>,
    pub keepalive: Arc<dyn SseKeepalive>,
    pub completion: Arc<PassThroughSuccessCompletion>,
    pub worker: Arc<dyn StreamLoggingQueue>,
    pub binder: Arc<dyn ReservationBinder>,
    pub streaming: Arc<StreamLifecycle>,
    pub settings: HandlerSettings,
}

pub enum ReplyBody {
    Bytes(Bytes),
    Stream(BoxStream<'static, Result<Bytes, RelayError>>),
}

pub struct PassThroughReply {
    pub status: u16,
    pub headers: IndexMap<String, String>,
    pub body: ReplyBody,
}

pub struct PassThroughHandler {
    pub deps: HandlerDeps,
}

impl PassThroughHandler {
    pub async fn handle(
        &self,
        args: &PassThroughArgs,
        req: &IncomingRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<PassThroughReply, Box<ProxyException>> {
        Box::pin(self.dispatch(args, req, auth))
            .await
            .or_else(|failure| failure_reply(self, &failure, auth))
    }

    // pass_through_request's try block from the usage call after the send to the buffered Response.
    async fn dispatch(
        &self,
        args: &PassThroughArgs,
        req: &IncomingRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<PassThroughReply, HandlerFailure> {
        let mut prepared = self.deps.prep.prepare(args, req, auth).map_err(|failure| {
            HandlerFailure::from_prepare(failure, args.custom_llm_provider.clone())
        })?;
        let response = self
            .deps
            .sender
            .send(&prepared, req)
            .await
            .map_err(|error| HandlerFailure::from_error(&prepared, &error))?;
        let usage =
            apply_upstream_reported_usage(&mut prepared.state.call, response.response.headers());
        let status = response.response.status().as_u16();
        let explicit_stream = prepared.stream == Some(true);
        let detected_stream = !explicit_stream && streaming_response(response.response.headers());
        let buffer = buffer_response(status, response.response.headers());
        let call = ReplyCall {
            handler: self,
            prepared,
            response,
            req,
            auth,
            usage,
        };
        if explicit_stream || detected_stream {
            return Box::pin(call.reply(ReplyShape::Streamed)).await;
        }
        if buffer {
            return Box::pin(buffered_reply(call)).await;
        }
        Box::pin(call.reply(ReplyShape::Relayed)).await
    }
}
