use std::io;
use std::sync::{Arc, Mutex};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_http::error::HttpError;
use betterlite_http::passthrough::error_body::ChunkStream;
use betterlite_http::passthrough::get_response_headers;
use betterlite_http::proxy::StreamResponse;
use betterlite_logging::passthrough_logging_state::usage::UpstreamReportedUsage;
use betterlite_logging::passthrough_stream_lifecycle::chunk_processor::{
    ChunkProcessorCall, chunk_processor,
};
use betterlite_logging::passthrough_stream_lifecycle::failure::StreamFailure;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use futures_util::Stream;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use http::StatusCode;
use http::header::HeaderMap;

use super::super::request_prep::types::{
    FailureCause, IncomingRequest, PreparedRequest, ProxyHooks, ResponseView,
};
use super::errors::HandlerFailure;
use super::jobs::HandlerFailureHook;
use super::logging::{failure_payload, logging_view, principal_facts, stream_endpoint_type};
use super::ports::{SseByteStream, keepalive_seconds};
use super::reply::{apply_header_map, body_json, index_map_of, json_map_of};
use super::{PassThroughHandler, PassThroughReply, ReplyBody};
use crate::pass_through_logging::byte_relay::RelayError;
use crate::passthrough::error_relay::{
    FailureReporting, LoggingRedaction, RelayResponse, log_upstream_failure,
};

// the streaming half of pass_through_request, from the upstream failure log to the wrapped body
pub(super) struct SseRelay<'call> {
    pub(super) handler: &'call PassThroughHandler,
    pub(super) prepared: &'call PreparedRequest,
    pub(super) req: &'call IncomingRequest,
    pub(super) auth: &'call UserAPIKeyAuth,
    pub(super) usage: Option<UpstreamReportedUsage>,
}

struct RelayedSse {
    status: u16,
    response_headers: HeaderMap,
    relay_headers: HeaderMap,
    body: ChunkStream,
}

impl SseRelay<'_> {
    pub(super) async fn reply(
        self,
        upstream: StreamResponse,
    ) -> Result<PassThroughReply, HandlerFailure> {
        self.prepared.logging_obj.object.edit(&mut |state| {
            state.stream = Some(true);
            state
                .model_call_details
                .insert("stream".to_owned(), Json::Bool(true));
        });
        let status = upstream.response.status().as_u16();
        let upstream_headers = upstream.response.headers().clone();
        let url_text = self.prepared.url.to_string();
        let relay = RelayResponse {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            method: self.req.method.as_str().to_owned(),
            url: url_text.clone(),
            headers: upstream_headers,
            body: upstream.body_stream(),
        };
        let midstream_payload = failure_payload(self.prepared, None)?;
        let hook_payload = json_map_of(&midstream_payload)
            .map_err(|error| HandlerFailure::from_error(self.prepared, &error))?;
        let relayed = self.report_failure(relay).await?;
        let relayed_status = relayed.status;
        let response_headers = index_map_of(&relayed.response_headers);
        let body = self.stream_body(relayed, url_text, hook_payload);
        Ok(PassThroughReply {
            status: relayed_status,
            headers: response_headers,
            body: ReplyBody::Stream(body),
        })
    }

    async fn report_failure(&self, relay: RelayResponse) -> Result<RelayedSse, HandlerFailure> {
        let facts = principal_facts(self.auth);
        let view = logging_view(&self.prepared.logging_obj.object);
        let hook = HandlerFailureHook {
            hooks: self.handler.deps.hooks.as_ref(),
            auth: self.auth,
        };
        let redaction = LoggingRedaction {
            global: self
                .handler
                .deps
                .settings
                .logging_privacy
                .turn_off_message_logging,
        };
        let payload = failure_payload(self.prepared, self.usage.as_ref())?;
        let relayed = log_upstream_failure(
            relay,
            FailureReporting {
                user_api_key_dict: &facts,
                request_payload: payload,
                logging_obj: &view,
                hook: &hook,
                redaction: &redaction,
            },
        )
        .await;
        let status = relayed.status.as_u16();
        let response_headers = self.response_headers(&relayed)?;
        Ok(RelayedSse {
            status,
            response_headers,
            relay_headers: relayed.headers,
            body: relayed.body,
        })
    }

    // get_response_headers with the call id, then the response headers hook's map on top
    fn response_headers(&self, relayed: &RelayResponse) -> Result<HeaderMap, HandlerFailure> {
        let base = get_response_headers(&relayed.headers, Some(&self.prepared.call_id), None);
        let response_view = ResponseView {
            status: relayed.status.as_u16(),
            headers: relayed.headers.clone(),
        };
        let callback = self
            .handler
            .deps
            .hooks
            .post_call_headers_hook(
                &self.prepared.body,
                self.auth,
                &response_view,
                &self.req.headers,
            )
            .map_err(|error| HandlerFailure::from_error(self.prepared, &error))?;
        Ok(apply_header_map(base, callback))
    }

    // chunk_processor, then the mid-stream failure report, then the keepalive pings around both
    fn stream_body(
        &self,
        relayed: RelayedSse,
        url_text: String,
        hook_payload: JsonMap,
    ) -> BoxStream<'static, Result<Bytes, RelayError>> {
        let slot: Arc<Mutex<Option<HttpError>>> = Arc::new(Mutex::new(None));
        let chunks = upstream_failures(relayed.body, Arc::clone(&slot));
        let call = ChunkProcessorCall {
            lifecycle: Arc::clone(&self.handler.deps.streaming),
            logging_obj: Arc::clone(&self.prepared.logging_obj.object),
            endpoint_type: stream_endpoint_type(self.prepared.endpoint_type),
            start_time: self.prepared.start_time,
            url_route: url_text,
            request_body: body_json(&self.prepared.body),
            status_code: relayed.status,
        };
        let processed = chunk_processor(call, chunks);
        let reporting = MidStreamReporting {
            hooks: Arc::clone(&self.handler.deps.hooks),
            auth: self.auth.clone(),
            payload: hook_payload,
            status: relayed.status,
            slot,
        };
        let reported = reporting.wrap(processed);
        let pinged = self.handler.deps.keepalive.wrap(
            reported,
            keepalive_seconds(&self.handler.deps.settings.keepalive),
            &relayed.relay_headers,
        );
        pinged
            .map(|item| item.map(Bytes::from).map_err(RelayError::Upstream))
            .boxed()
    }
}

// the upstream error is logged by B3610's logger, which owns the relayed body it replays from
struct MidStreamReporting {
    hooks: Arc<dyn ProxyHooks>,
    auth: UserAPIKeyAuth,
    payload: JsonMap,
    status: u16,
    slot: Arc<Mutex<Option<HttpError>>>,
}

impl MidStreamReporting {
    // post_call_failure_hook for a mid-stream error, whose failure never masks the upstream one
    fn report(&self, failure: &StreamFailure) {
        let cause = FailureCause::Other(failure.message().to_owned());
        let hook_result = self.hooks.post_call_failure_hook(
            &self.auth,
            &cause,
            self.payload.clone(),
            Some(failure.traceback().to_owned()),
        );
        if let Err(error) = hook_result {
            tracing::warn!(
                "pass_through_endpoint: post_call_failure_hook raised for a mid-stream upstream error: {error}"
            );
        }
    }

    // _relay_reporting_failures: report the first mid-stream error unless upstream already failed
    fn wrap<S>(self, chunks: S) -> SseByteStream
    where
        S: Stream<Item = Result<Vec<u8>, StreamFailure>> + Send + 'static,
    {
        async_stream::stream! {
            let mut pinned = Box::pin(chunks);
            while let Some(item) = pinned.next().await {
                match item {
                    Ok(bytes) => yield Ok(bytes),
                    Err(failure) => {
                        if self.status < 400 {
                            self.report(&failure);
                        }
                        let original = self.slot.lock().map_or(None, |mut guard| guard.take());
                        yield Err(original.unwrap_or_else(|| HttpError::Required {
                            field_name: failure.message().to_owned(),
                        }));
                        break;
                    }
                }
            }
        }
        .boxed()
    }
}

// chunk_processor wants a StreamFailure, and the original error stays in the slot for the report
fn upstream_failures(
    stream: ChunkStream,
    slot: Arc<Mutex<Option<HttpError>>>,
) -> impl Stream<Item = Result<Vec<u8>, StreamFailure>> + Send + 'static {
    stream.map(move |item| match item {
        Ok(chunk) => Ok(chunk),
        Err(error) => {
            let message = error.to_string();
            let cause_message = message.clone();
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(error);
            }
            Err(StreamFailure::upstream(
                "HttpError".to_owned(),
                message.clone(),
                message,
                Arc::new(io::Error::other(cause_message)),
            ))
        }
    })
}
