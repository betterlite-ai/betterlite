use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::callback_logger::event::UpstreamRequest;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_logging_state::usage::UpstreamReportedUsage;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;

use super::super::request_prep::types::PreparedRequest;
use super::errors::HandlerFailure;
use super::reply::request_data_of;
use crate::passthrough::failure_payload::build_failure_payload;
use crate::passthrough::request_context::PassthroughLoggingObj;

// LoggingState has no Clone and the logging object hands out only a reference, so the queued job copies its fields
macro_rules! copied_state {
    ($state:ident; $($cloned:ident),+; $($copied:ident),+) => {
        LoggingState {
            $($cloned: $state.$cloned.clone(),)+
            $($copied: $state.$copied,)+
            httpx_response: $state.httpx_response.as_ref().map(|response| UpstreamResponse {
                status: response.status,
                headers: response.headers.clone(),
                body: response.body.clone(),
            }),
            upstream_request: $state.upstream_request.as_ref().map(|request| UpstreamRequest {
                url: request.url.clone(),
                headers: request.headers.clone(),
                body: request.body.clone(),
            }),
        }
    };
}

// the success handlers own their call log, so the request's state is copied before it is queued
pub(super) fn call_log_snapshot(logging_obj: &StreamLoggingObject) -> Option<LoggingState> {
    logging_obj.read(&mut |state| {
        copied_state!(state;
            model, messages, call_type, litellm_call_id, litellm_trace_id, litellm_session_id,
            function_id, litellm_params, optional_params, user, stream_options,
            custom_llm_provider, model_call_details, response_timing_metrics, dynamic_callbacks,
            callback_dynamic_params, trusted_callback_vars, standard_built_in_tools_params,
            applied_guardrails, truncated_messages_for_logging, cost_breakdown,
            streamed_anthropic_message_id, shadow_eval_request_snapshot, correlation,
            request_slot;
            stream, start_time, litellm_request_debug, cost, message_copy_duration_ms,
            callback_duration_ms, completion_start_time, request_logging, billed_token_rates,
            deferred, callback_policy
        )
    })
}

// LiteLLMLoggingObj's model_call_details, which the failure reporting reads
pub(super) fn logging_view(logging_obj: &StreamLoggingObject) -> PassthroughLoggingObj {
    logging_obj
        .read(&mut |state| PassthroughLoggingObj {
            model_call_details: state.model_call_details.clone(),
        })
        .unwrap_or_default()
}

// UserAPIKeyAuth as the failure hook port takes it
pub(super) fn principal_facts(auth: &UserAPIKeyAuth) -> PrincipalFacts {
    serde_json::to_value(auth)
        .and_then(serde_json::from_value::<PrincipalFacts>)
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "the authenticated key could not be read as principal facts");
            PrincipalFacts::default()
        })
}

// _build_passthrough_failure_request_payload, with the upstream usage where a path takes it
pub(super) fn failure_payload(
    prepared: &PreparedRequest,
    usage: Option<&UpstreamReportedUsage>,
) -> Result<RequestData, HandlerFailure> {
    let body = request_data_of(&prepared.body)
        .map_err(|error| HandlerFailure::from_error(prepared, &error))?;
    let view = logging_view(&prepared.logging_obj.object);
    Ok(build_failure_payload(
        Some(&body),
        Some(&prepared.kwargs),
        Some(&view),
        prepared.custom_llm_provider.as_deref(),
        usage,
    ))
}

#[cfg(test)]
mod regression_tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use betterlite_http::proxy::UpstreamResponse;
    use betterlite_logging::callback_logger::event::UpstreamRequest;
    use betterlite_logging::logging_state::correlation::{
        CorrelationContext, CorrelationSettings, CorrelationSetup,
    };
    use betterlite_logging::logging_state::{LoggingInit, LoggingState};
    use betterlite_logging::passthrough_stream_logging::object::{
        StreamLoggingObject, StreamLoggingState, StreamSuccessCall, StreamSuccessDispatch,
    };
    use http::{HeaderMap, HeaderValue};
    use rstest::rstest;
    use url::Url;

    use super::call_log_snapshot;

    struct NoDispatch;

    #[async_trait]
    impl StreamSuccessDispatch for NoDispatch {
        async fn dispatch_success(&self, _call: StreamSuccessCall<'_>) {}
    }

    fn logging_state() -> LoggingState {
        let init = LoggingInit {
            model: "model".to_owned(),
            call_type: "pass_through_endpoint".to_owned(),
            start_time: chrono::DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00").unwrap(),
            litellm_call_id: "call-1".to_owned(),
            function_id: "function-1".to_owned(),
            messages: None,
            stream: Some(true),
            litellm_trace_id: Some("trace-1".to_owned()),
            kwargs: Default::default(),
            litellm_params: Default::default(),
            callback_dynamic_params: Default::default(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: Default::default(),
            dynamic_callbacks: Default::default(),
            applied_guardrails: None,
            request_logging: Default::default(),
            callback_policy: Default::default(),
        };
        let mut context = CorrelationContext::default();
        let setup = CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        };
        LoggingState::new(
            init,
            setup,
            &betterlite_redact::secret::Redactor::new(16).unwrap(),
            || "trace-generated".to_owned(),
            || Duration::ZERO,
        )
        .unwrap()
    }

    #[rstest]
    #[case::present(true)]
    #[case::absent(false)]
    #[test]
    fn call_log_snapshot_preserves_optional_upstream_request(#[case] include_request: bool) {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        let request = UpstreamRequest {
            url: Url::parse("https://api.anthropic.com/v1/messages").unwrap(),
            headers,
            body: b"upstream-body".to_vec(),
        };
        let mut state = logging_state();
        if include_request {
            state.upstream_request = Some(request.clone());
        }
        state.httpx_response = Some(UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: Vec::new(),
        });
        let object = StreamLoggingObject {
            slot: Mutex::new(Some(StreamLoggingState {
                logging: state,
                correlation: CorrelationContext::default(),
            })),
            dispatch: Arc::new(NoDispatch),
        };
        let snapshot = call_log_snapshot(&object).expect("the stored logging state");
        assert_eq!(snapshot.upstream_request.is_some(), include_request);
        if include_request {
            let copied = snapshot
                .upstream_request
                .as_ref()
                .expect("the upstream request");
            assert_eq!(copied.url, request.url);
            assert_eq!(copied.headers, request.headers);
            assert_eq!(copied.body, request.body);
        }
    }
}
