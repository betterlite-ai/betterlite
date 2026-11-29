use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_logging_state::usage::UpstreamReportedUsage;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_logging::passthrough_stream_logging::types::EndpointType as StreamEndpointType;

use super::super::request_prep::types::PreparedRequest;
use super::errors::HandlerFailure;
use super::reply::request_data_of;
use crate::passthrough::EndpointType;
use crate::passthrough::failure_payload::build_failure_payload;
use crate::passthrough::request_context::PassthroughLoggingObj;

// LoggingState has no Clone and the logging object hands out only a reference, so the queued job copies its fields
macro_rules! copied_state {
    ($state:ident; $($cloned:ident),+; $($copied:ident),+) => {
        LoggingState {
            $($cloned: $state.$cloned.clone(),)+
            $($copied: $state.$copied,)+
        }
    };
}

// the success handlers own their call log, so the request's state is copied before it is queued
pub(super) fn call_log_snapshot(logging_obj: &StreamLoggingObject) -> Option<LoggingState> {
    logging_obj.read(&mut |state| {
        let mut copy = copied_state!(state;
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
        );
        copy.httpx_response = state
            .httpx_response
            .as_ref()
            .map(|response| UpstreamResponse {
                status: response.status,
                headers: response.headers.clone(),
                body: response.body.clone(),
            });
        copy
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

// betterlite-server's EndpointType on betterlite-logging's copy
pub(super) const fn stream_endpoint_type(endpoint: EndpointType) -> StreamEndpointType {
    match endpoint {
        EndpointType::VertexAi => StreamEndpointType::VertexAi,
        EndpointType::Gemini => StreamEndpointType::Gemini,
        EndpointType::Anthropic => StreamEndpointType::Anthropic,
        EndpointType::OpenAi => StreamEndpointType::OpenAi,
        EndpointType::Tinyfish => StreamEndpointType::Tinyfish,
        EndpointType::Generic => StreamEndpointType::Generic,
        EndpointType::Decisions => StreamEndpointType::Decisions,
    }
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
