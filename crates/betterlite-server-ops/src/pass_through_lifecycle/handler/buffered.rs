use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_error::envelope::error_body_call_id;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::usage::UpstreamReportedUsage;
use betterlite_logging::private_json::safe_json::{DEFAULT_MAX_RECURSE_DEPTH, safe_dumps};
use betterlite_models::decisions::Json;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset, Utc};
use futures_util::{StreamExt as _, stream};
use http::{StatusCode, header::HeaderMap};

use super::super::request_prep::errors::PassThroughError;
use super::super::request_prep::types::{IncomingRequest, PreparedRequest, ResponseView};
use super::errors::HandlerFailure;
use super::jobs::{HandlerFailureHook, SuccessJob, enqueue_success};
use super::logging::{call_log_snapshot, failure_payload, logging_view, principal_facts};
use super::reply::{
    guardrail_hook_data, index_map_of, json_map_of, json_type_name, parse_body, response_body_of,
    with_call_id,
};
use super::streams::{ReplyCall, relayed_headers};
use super::{PassThroughHandler, PassThroughReply, ReplyBody};
use betterlite_server_passthrough::pass_through_logging::success_completion::exchange::{
    ExchangeBody, UpstreamExchange,
};
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PassThroughRequestState;
use betterlite_server_passthrough::passthrough::error_relay::{
    FailureReporting, LoggingRedaction, RelayResponse, log_upstream_failure,
};

const CALL_ID_HEADER: &str = "x-litellm-call-id";

// the parsed body and what the client gets for it, as the guardrail step rewrites both
struct BufferedOutcome {
    body: Option<Json>,
    content: Bytes,
    modified: bool,
    guardrail_data: Option<RequestData>,
}

// the buffered branch: the whole upstream body read, guardrailed and answered in one Response
struct BufferedCall<'call> {
    handler: &'call PassThroughHandler,
    prepared: PreparedRequest,
    req: &'call IncomingRequest,
    auth: &'call UserAPIKeyAuth,
    usage: Option<UpstreamReportedUsage>,
    status: u16,
    headers: HeaderMap,
    original: Bytes,
    outcome: BufferedOutcome,
}

// The type's one inherent impl is in streams.rs, so the buffered branch is a free function here.
pub(super) async fn buffered_reply(
    call: ReplyCall<'_>,
) -> Result<PassThroughReply, HandlerFailure> {
    let ReplyCall {
        handler,
        prepared,
        response,
        req,
        auth,
        usage,
    } = call;
    let limit = prepared.client.limits.body_bytes;
    let upstream = response
        .buffered(limit)
        .await
        .map_err(|error| HandlerFailure::from_error(&prepared, &error))?;
    let original = Bytes::from(upstream.body);
    let outcome = BufferedOutcome {
        body: parse_body(&original),
        content: original.clone(),
        modified: false,
        guardrail_data: None,
    };
    let buffered = BufferedCall {
        handler,
        prepared,
        req,
        auth,
        usage,
        status: upstream.status,
        headers: upstream.headers,
        original,
        outcome,
    };
    Box::pin(buffered.run()).await
}

impl BufferedCall<'_> {
    async fn run(mut self) -> Result<PassThroughReply, HandlerFailure> {
        match self.steps().await {
            Ok(reply) => Ok(reply),
            Err(failure) => Err(self.attach_guardrails(failure)),
        }
    }

    async fn steps(&mut self) -> Result<PassThroughReply, HandlerFailure> {
        self.report().await?;
        self.guardrails()?;
        self.prepared.state.payload.response_body = self
            .outcome
            .body
            .as_ref()
            .and_then(|body| serde_json::to_value(body).ok());
        let end_time = Utc::now().fixed_offset();
        if self.status < 400 {
            self.enqueue(end_time);
        }
        let mut headers = self.response_headers()?;
        let content = self.full_content(&headers)?;
        if self.outcome.modified {
            headers.remove("content-length");
        }
        Ok(PassThroughReply {
            status: self.status,
            headers: index_map_of(&headers),
            body: ReplyBody::Bytes(content),
        })
    }

    // _log_passthrough_upstream_failure with the response body already parsed into the payload
    async fn report(&self) -> Result<(), HandlerFailure> {
        let mut payload = failure_payload(&self.prepared, self.usage.as_ref())?;
        payload.insert(
            "response_body".to_owned(),
            self.outcome.body.clone().unwrap_or(Json::Null),
        );
        let facts = principal_facts(self.auth);
        let view = logging_view(&self.prepared.logging_obj.object);
        let hook = HandlerFailureHook {
            hooks: self.handler.deps.hooks.as_ref(),
            auth: self.auth,
        };
        let privacy = &self.handler.deps.settings.logging_privacy;
        let redaction = LoggingRedaction {
            global: privacy.turn_off_message_logging,
        };
        let reported_body = self.original.to_vec();
        let relay = RelayResponse {
            status: StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            method: self.req.method.as_str().to_owned(),
            url: self.prepared.url.to_string(),
            headers: self.headers.clone(),
            body: stream::once(async move { Ok(reported_body) }).boxed(),
        };
        let reporting = FailureReporting {
            user_api_key_dict: &facts,
            request_payload: payload,
            logging_obj: &view,
            hook: &hook,
            redaction: &redaction,
        };
        log_upstream_failure(relay, reporting).await;
        Ok(())
    }

    // POST-CALL GUARDRAILS: only a successful, JSON, guardrailed response goes through the hook
    fn guardrails(&mut self) -> Result<(), HandlerFailure> {
        let Some(response_value) = self.outcome.body.clone() else {
            tracing::debug!(
                "pass_through_endpoint: response body not JSON-parseable, skipping post-call guardrails"
            );
            return Ok(());
        };
        if self.status >= 400 || self.prepared.guardrails_to_run.is_empty() {
            return Ok(());
        }
        let hook_data = guardrail_hook_data(&self.prepared.body, &self.prepared.guardrails_to_run)
            .map_err(|error| HandlerFailure::from_error(&self.prepared, &error))?;
        let hook_json = json_map_of(&hook_data)
            .map_err(|error| HandlerFailure::from_error(&self.prepared, &error))?;
        self.outcome.guardrail_data = Some(hook_data);
        let result =
            self.handler
                .deps
                .hooks
                .post_call_success_hook(hook_json, self.auth, response_value);
        self.rewrite(result)
    }

    // a dict reply replaces the content and marks it modified, anything else keeps the original
    fn rewrite(&mut self, result: Result<Json, PassThroughError>) -> Result<(), HandlerFailure> {
        match result {
            Ok(Json::Object(fields)) => {
                let updated = Json::Object(fields);
                let text = safe_dumps(&updated, DEFAULT_MAX_RECURSE_DEPTH, None)
                    .map_err(|error| HandlerFailure::from_error(&self.prepared, &error))?;
                self.outcome.content = Bytes::from(text.into_bytes());
                self.outcome.modified = true;
                self.outcome.body = Some(updated);
                Ok(())
            }
            Ok(other) => {
                tracing::debug!(
                    "pass_through_endpoint: post_call_success_hook returned {}, expected dict \u{2014} using original response",
                    json_type_name(&other)
                );
                self.outcome.body = Some(other);
                Ok(())
            }
            Err(error) => Err(HandlerFailure::from_error(&self.prepared, &error)),
        }
    }

    // pass_through_async_success_handler's enqueue for an accepted upstream, then the reservation bind
    fn enqueue(&self, end_time: DateTime<FixedOffset>) {
        let Some(call_log) = call_log_snapshot(&self.prepared.logging_obj.object) else {
            tracing::error!(
                "The pass-through logging object had no state for the buffered response"
            );
            return;
        };
        let job = SuccessJob {
            completion: Arc::clone(&self.handler.deps.completion),
            logging_obj: Arc::clone(&self.prepared.logging_obj.object),
            call_log,
            exchange: UpstreamExchange {
                status_code: self.status,
                response_headers: self.headers.clone(),
                request_method: self.req.method.clone(),
                request_url: self.prepared.url.clone(),
                request_headers: self.prepared.upstream_headers.clone(),
                body: ExchangeBody::Bytes(self.original.clone()),
            },
            response_body: response_body_of(self.outcome.body.as_ref()),
            url_route: self.prepared.url.to_string(),
            start_time: self.prepared.start_time,
            end_time,
            request_body: self.prepared.body.clone(),
            custom_llm_provider: self.prepared.custom_llm_provider.clone(),
            state: PassThroughRequestState {
                call: self.prepared.state.call,
                payload: self.prepared.state.payload.clone(),
            },
            kwargs: PassThroughLoggingKwargs {
                entries: self.prepared.kwargs.to_data(),
            },
        };
        enqueue_success(
            job,
            self.handler.deps.worker.as_ref(),
            self.handler.deps.binder.as_ref(),
        );
    }

    // get_custom_headers with the target url as the api base, then the response headers hook
    fn response_headers(&self) -> Result<HeaderMap, HandlerFailure> {
        let view = ResponseView {
            status: self.status,
            headers: self.headers.clone(),
        };
        relayed_headers(
            &self.handler.deps,
            &self.prepared,
            self.auth,
            &view,
            &self.req.headers,
        )
    }

    // the error-body call id rule for responses that carry no success body to relay
    fn full_content(&self, headers: &HeaderMap) -> Result<Bytes, HandlerFailure> {
        let Some(Json::Object(fields)) = self
            .outcome
            .body
            .as_ref()
            .filter(|_body| self.status >= 400)
        else {
            return Ok(self.outcome.content.clone());
        };
        let emitted = headers
            .get(CALL_ID_HEADER)
            .and_then(|value| value.to_str().ok());
        let settings = &self.handler.deps.settings;
        let setting = settings.error_body_call_id.include_call_id_in_error_body;
        let Some(call_id) = error_body_call_id(setting, emitted) else {
            return Ok(self.outcome.content.clone());
        };
        let body = with_call_id(fields, call_id);
        let text = safe_dumps(&body, DEFAULT_MAX_RECURSE_DEPTH, None)
            .map_err(|error| HandlerFailure::from_error(&self.prepared, &error))?;
        Ok(Bytes::from(text.into_bytes()))
    }

    fn attach_guardrails(&self, mut failure: HandlerFailure) -> HandlerFailure {
        failure.guardrail_data = self.outcome.guardrail_data.clone().map(Box::new);
        failure
    }
}
